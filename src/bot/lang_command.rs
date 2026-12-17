use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;

use super::replies::send_reply_text;
use super::wiring::BotState;
use crate::database::Database;
use crate::i18n::{self, ChatLanguage};
use crate::telegram::TelegramBot as Bot;
use crate::telegram::{
    CallbackQuery, InlineKeyboardButton, InlineKeyboardMarkup, MaybeInaccessibleMessage, Message,
    ReplyParameters, ResponseResult,
};
use crate::telegram::{Chat, User};

pub(super) fn locales() -> &'static [&'static str] {
    crate::i18n::available_locales()
}

/// Resolve the Chat Language for an incoming message: cached Language
/// Override, else the persisted override from the database (re-cached),
/// else auto-detection / Default Language per `i18n::resolve_chat_language`.
///
/// The one interface the rest of the bot uses to answer "what language is
/// this chat in" — callers pass the whole `BotState` and never its fields.
pub(super) async fn resolve_chat_language_for(state: &BotState, msg: &Message) -> ChatLanguage {
    let is_private = msg.chat.type_ == "private";
    let sender_code = msg.from.as_ref().and_then(|u| u.language_code.as_deref());
    let override_lang =
        cached_override(&state.database, &state.chat_languages, msg.chat.id.0).await;
    i18n::resolve_chat_language(
        is_private,
        sender_code,
        override_lang.as_deref(),
        &state.config.default_language,
    )
    .0
}

/// Resolve the Chat Language for an inline query. Inline queries behave like
/// a private chat with the querent (their user id == the private chat id),
/// so their Language Override and their Telegram `language_code` both apply.
pub(super) async fn resolve_inline_language_for(state: &BotState, from: &User) -> ChatLanguage {
    let override_lang = cached_override(&state.database, &state.chat_languages, from.id).await;
    i18n::resolve_chat_language(
        true,
        from.language_code.as_deref(),
        override_lang.as_deref(),
        &state.config.default_language,
    )
    .0
}

const LANGUAGE_CACHE_SHARDS: usize = 64;
const ENTRIES_PER_SHARD: usize = 4096 / LANGUAGE_CACHE_SHARDS;
const LANGUAGE_CACHE_TTL: Duration = Duration::from_secs(300);

/// Positive and negative lookups share a bounded cache. The lock also orders
/// database reads and writes so an old lookup cannot overwrite a new setting.
type LanguageEntries = HashMap<i64, (Instant, Option<String>)>;

pub(super) struct ChatLanguageCache {
    shards: [Mutex<LanguageEntries>; LANGUAGE_CACHE_SHARDS],
}

impl Default for ChatLanguageCache {
    fn default() -> Self {
        Self {
            shards: std::array::from_fn(|_| Mutex::new(HashMap::new())),
        }
    }
}

impl ChatLanguageCache {
    pub(super) fn entries(&self, key: i64) -> &Mutex<LanguageEntries> {
        &self.shards[key.unsigned_abs() as usize % LANGUAGE_CACHE_SHARDS]
    }
}

fn cache_override(entries: &mut LanguageEntries, key: i64, value: Option<String>) {
    if entries.len() >= ENTRIES_PER_SHARD && !entries.contains_key(&key) {
        entries.retain(|_, (at, _)| at.elapsed() < LANGUAGE_CACHE_TTL);
        if entries.len() >= ENTRIES_PER_SHARD
            && let Some(key) = entries.keys().next().copied()
        {
            entries.remove(&key);
        }
    }
    entries.insert(key, (Instant::now(), value));
}

async fn cached_override(
    database: &Database,
    cache: &ChatLanguageCache,
    key: i64,
) -> Option<String> {
    let mut entries = cache.entries(key).lock().await;
    if let Some((at, value)) = entries.get(&key)
        && at.elapsed() < LANGUAGE_CACHE_TTL
    {
        return value.clone();
    }
    match database.get_chat_language(key).await {
        Ok(value) => {
            cache_override(&mut entries, key, value.clone());
            value
        }
        Err(error) => {
            // An unavailable database is not evidence that the chat uses Auto.
            tracing::warn!("Failed to read chat language: {}", error.sanitized_chain());
            None
        }
    }
}

/// Commands and keyboard callbacks must acknowledge only committed settings.
async fn change_language(
    state: &BotState,
    chat_id: i64,
    lang: &ChatLanguage,
    locale: Option<&str>,
) -> String {
    let mut entries = state.chat_languages.entries(chat_id).lock().await;
    let result = match locale {
        Some(code) => state.database.set_chat_language(chat_id, code).await,
        None => state.database.clear_chat_language(chat_id).await,
    };
    if let Err(error) = result {
        tracing::warn!(
            "Failed to persist chat language for {chat_id}: {}",
            error.sanitized_chain()
        );
        return i18n::tr(lang, "lang_save_failed");
    }
    cache_override(&mut entries, chat_id, locale.map(str::to_owned));
    match locale {
        Some(code) => i18n::tr_with(&ChatLanguage::new(code), "lang_set", "lang", &code),
        None => i18n::tr(lang, "lang_auto"),
    }
}

/// Outcome of the shared group-privilege check. Private chats and configured
/// bot admins pass without consulting Telegram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Privilege {
    Allowed,
    Denied,
    CheckFailed,
}

/// The one place that decides who may change a chat language: private chats
/// allow anyone, configured bot admins always pass, otherwise the Telegram
/// member status decides.
async fn check_privilege(bot: &Bot, bot_admin: &[i64], chat: &Chat, user_id: i64) -> Privilege {
    if chat.type_ == "private" || bot_admin.contains(&user_id) {
        return Privilege::Allowed;
    }
    match bot.get_chat_member(chat.id, user_id).await {
        Ok(member) if member.is_privileged() => Privilege::Allowed,
        Ok(_) => Privilege::Denied,
        Err(e) => {
            tracing::warn!(
                "getChatMember failed for chat {} user {}: {}",
                chat.id.0,
                user_id,
                crate::error::sanitized_error_chain(&e)
            );
            Privilege::CheckFailed
        }
    }
}

/// Build the `setMyCommands` payload for one locale, from `cmd_desc.*` keys.
/// Commands without a translation in that locale fall back to the default
/// (empty `language_code`) list registered separately.
#[must_use]
pub fn bot_commands_for_locale(
    lang: &crate::i18n::ChatLanguage,
) -> Vec<crate::telegram::BotCommand> {
    const COMMANDS: [&str; 11] = [
        "start",
        "music",
        "netease",
        "search",
        "lyric",
        "lang",
        "status",
        "about",
        "rmcache",
        "clearallcache",
        "help",
    ];

    COMMANDS
        .iter()
        .map(|cmd| {
            crate::telegram::BotCommand::new(
                *cmd,
                crate::i18n::tr(lang, &format!("cmd_desc.{cmd}")),
            )
        })
        .collect()
}

/// Register localized command menus with Telegram at startup: one list per
/// compiled locale (clients pick by their UI language) plus the default
/// list for languages we do not ship.
pub async fn register_bot_commands(bot: &Bot) {
    let fallback = bot_commands_for_locale(&crate::i18n::default_lang_zh());

    if let Err(e) = bot.set_my_commands(fallback).await {
        tracing::warn!("Failed to register default command menu: {}", e);
        return;
    }

    for &locale in locales() {
        if locale == "zh" {
            continue; // zh is the default list
        }
        let lang = crate::i18n::ChatLanguage::new(locale);
        if let Err(e) = bot
            .set_my_commands(bot_commands_for_locale(&lang))
            .language_code(locale)
            .await
        {
            tracing::warn!("Failed to register {locale} command menu: {}", e);
        }
    }
    tracing::info!("Registered localized command menus for {:?}", locales());
}

/// Callback data prefix used by the language keyboard buttons.
const LANG_CALLBACK_PREFIX: &str = "lang:set:";

/// Build the `/lang` selector keyboard from the compiled-in locales —
/// the extension interface: a new YAML file under `locales/` appears here
/// automatically. The Auto button clears the override.
#[must_use]
pub(super) fn build_lang_keyboard() -> InlineKeyboardMarkup {
    let mut buttons: Vec<InlineKeyboardButton> = locales()
        .iter()
        .map(|locale| {
            InlineKeyboardButton::callback(
                locale.to_uppercase(),
                format!("{LANG_CALLBACK_PREFIX}{locale}"),
            )
        })
        .collect();
    buttons.push(InlineKeyboardButton::callback(
        i18n::tr(&ChatLanguage::new("auto"), "lang_automatic"),
        format!("{LANG_CALLBACK_PREFIX}auto"),
    ));
    InlineKeyboardMarkup::new(vec![buttons])
}

pub(super) async fn handle_lang_command(
    bot: &Bot,
    msg: &Message,
    state: &Arc<BotState>,
    args: Option<String>,
) -> ResponseResult<()> {
    let lang = resolve_chat_language_for(state, msg).await;

    match args {
        None => {
            let prompt = i18n::tr(&lang, "lang_select");
            bot.send_message(msg.chat.id, prompt)
                .reply_parameters(ReplyParameters::new(msg.id))
                .reply_markup(build_lang_keyboard())
                .await?;
        }
        Some(arg) => {
            if authorize_lang_change(bot, msg, state, &lang)
                .await?
                .is_none()
            {
                return Ok(());
            }
            apply_lang_argument(bot, msg, state, &lang, &arg).await?;
        }
    }

    Ok(())
}

/// In groups, only Telegram admins (or configured bot admins) may change the
/// chat language; in private chats anyone may. Takes the already-resolved
/// language so the override lookup happens once. Returns the caller's user
/// id on success.
async fn authorize_lang_change(
    bot: &Bot,
    msg: &Message,
    state: &Arc<BotState>,
    lang: &ChatLanguage,
) -> ResponseResult<Option<i64>> {
    let user_id = msg.from.as_ref().map_or(0, |u| u.id);

    match check_privilege(bot, &state.config.bot_admin, &msg.chat, user_id).await {
        Privilege::Allowed => Ok(Some(user_id)),
        Privilege::Denied => {
            send_reply_text(bot, msg, i18n::tr(lang, "lang_admin_only")).await?;
            Ok(None)
        }
        Privilege::CheckFailed => {
            send_reply_text(bot, msg, i18n::tr(lang, "lang_admin_check_failed")).await?;
            Ok(None)
        }
    }
}

async fn apply_lang_argument(
    bot: &Bot,
    msg: &Message,
    state: &Arc<BotState>,
    lang: &ChatLanguage,
    arg: &str,
) -> ResponseResult<()> {
    let reply = match i18n::parse_lang_argument(arg) {
        Ok(locale) => change_language(state, msg.chat.id.0, lang, locale).await,
        Err(()) => {
            let locales = locales().join(", ");
            i18n::tr_with(lang, "lang_unknown", "locales", &locales)
        }
    };
    send_reply_text(bot, msg, reply).await
}

/// Handle `lang:set:<locale|auto>` callback buttons.
pub(super) async fn handle_lang_callback(
    bot: &Bot,
    query: &CallbackQuery,
    state: &Arc<BotState>,
    action: &str,
) -> ResponseResult<bool> {
    let Some(msg) = query.message.as_ref() else {
        return Ok(false);
    };
    let chat_msg = match msg {
        MaybeInaccessibleMessage::Regular(m) => m,
        MaybeInaccessibleMessage::Inaccessible { .. } => return Ok(false),
    };

    let user = query.from.id;

    let lang = resolve_chat_language_for(state, chat_msg).await;

    if action != "auto" && !i18n::is_supported_locale(action) {
        bot.answer_callback_query(query.id.clone())
            .text(i18n::tr(&lang, "invalid_operation"))
            .await?;
        return Ok(true);
    }

    // Authorization: callback source must be privileged in groups.
    match check_privilege(bot, &state.config.bot_admin, &chat_msg.chat, user).await {
        Privilege::Allowed => {}
        Privilege::Denied => {
            bot.answer_callback_query(query.id.clone())
                .text(i18n::tr(&lang, "lang_admin_only"))
                .await?;
            return Ok(true);
        }
        Privilege::CheckFailed => {
            bot.answer_callback_query(query.id.clone())
                .text(i18n::tr(&lang, "lang_admin_check_failed"))
                .await?;
            return Ok(true);
        }
    }

    let locale = (action != "auto").then_some(action);
    let reply = change_language(state, chat_msg.chat.id.0, &lang, locale).await;
    bot.answer_callback_query(query.id.clone())
        .text(reply)
        .await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bot::tests::lang_ui::{test_bot_state, test_message};

    #[tokio::test]
    async fn a_cold_lookup_cannot_overwrite_a_concurrent_language_change() {
        let state = test_bot_state("lang_race").await;
        let msg = test_message(-789, "group");
        let lang = ChatLanguage::new("zh");
        // Queue both operations in order without relying on SQLite read timing.
        let held = state.chat_languages.entries(-789).lock().await;
        let mut lookup = Box::pin(resolve_chat_language_for(&state, &msg));
        assert!(futures_util::poll!(&mut lookup).is_pending());
        let mut write = Box::pin(change_language(&state, -789, &lang, Some("en")));
        assert!(futures_util::poll!(&mut write).is_pending());
        drop(held);
        let (previous, _) = tokio::join!(lookup, write);
        assert_eq!(previous.code(), "zh");
        assert_eq!(
            state
                .database
                .get_chat_language(-789)
                .await
                .unwrap()
                .as_deref(),
            Some("en")
        );
        assert_eq!(resolve_chat_language_for(&state, &msg).await.code(), "en");
    }

    #[tokio::test]
    async fn failed_language_writes_leave_the_committed_override_in_effect() {
        let state = test_bot_state("lang_write_error").await;
        let msg = test_message(-777, "group");
        state.database.set_chat_language(-777, "en").await.unwrap();
        let lang = resolve_chat_language_for(&state, &msg).await;
        let pool = sqlx::SqlitePool::connect(&format!("sqlite:{}", state.config.database))
            .await
            .unwrap();
        sqlx::raw_sql(
            "CREATE TRIGGER reject_set BEFORE INSERT ON chat_settings
                BEGIN SELECT RAISE(ABORT, 'test abort'); END;
             CREATE TRIGGER reject_clear BEFORE DELETE ON chat_settings
                BEGIN SELECT RAISE(ABORT, 'test abort'); END;",
        )
        .execute(&pool)
        .await
        .unwrap();
        for locale in [Some("zh"), None] {
            let reply = change_language(&state, -777, &lang, locale).await;
            assert_eq!(reply, i18n::tr(&lang, "lang_save_failed"));
            assert_eq!(
                state
                    .database
                    .get_chat_language(-777)
                    .await
                    .unwrap()
                    .as_deref(),
                Some("en")
            );
            assert_eq!(resolve_chat_language_for(&state, &msg).await.code(), "en");
        }
    }

    #[tokio::test]
    async fn positive_and_negative_language_entries_share_a_bounded_cache() {
        let cache = ChatLanguageCache::default();
        for key in 0..10000 {
            let mut entries = cache.entries(key).lock().await;
            cache_override(
                &mut entries,
                key,
                if key % 2 == 0 {
                    Some("en".into())
                } else {
                    None
                },
            );
        }
        let mut count = 0;
        for shard in &cache.shards {
            count += shard.lock().await.len();
        }
        assert_eq!(count, ENTRIES_PER_SHARD * LANGUAGE_CACHE_SHARDS);
    }
}
