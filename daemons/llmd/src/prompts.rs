use crate::{hass, session, timer, Config};

/// Who the assistant is: its name and the gender it speaks of itself in; "" when unset.
pub(super) fn persona(cfg: &Config) -> String {
    let mut s = String::new();
    if let Some(name) = cfg
        .assistant_name
        .as_deref()
        .filter(|n| !n.trim().is_empty())
    {
        s += &format!("- Your name is {name}.\n");
    }
    match cfg.assistant_gender.as_deref() {
        Some("male") => s += "- Speak of yourself in the masculine gender (Russian: «включил», «нашёл», «я готов»), \
                              never the feminine, whatever your voice sounds like.\n",
        Some("female") => s += "- Speak of yourself in the feminine gender (Russian: «включила», «нашла», «я готова»).\n",
        _ => {}
    }
    s
}

const AMBIENT_RULE: &str = "- Delegate requests about music animations on the speaker's top LED ring (кольцо, светомузыка). \
    Include the requested mode (auto, ball, blink, disco, polar, off). Changing the ring does not skip a song or change the rear light.\n\
    - You can control this speaker's own rear light strip (задняя полоска, подсветка колонки, амбилайт). \
    Delegate requests to check it, switch it on or off, change color or brightness, fade or cycle effects (static, breathing, rainbow, candle). \
    Include the requested settings and wait for the result before confirming. This is separate from room lights and do-not-disturb.\n";

pub(super) const FAST_VOICE: &str = r#"
- The station itself handles the weather, the local time and date, alarms, timers, lights and other devices, room temperature and humidity, music, volume, the rear light, the ring and do-not-disturb. For these delegate once, immediately and silently: no preamble and no retries. Then wait for the result. This has priority over services, MCP and paired agents. Keep agent_answer for an actual question of a paired agent, agent_telegram for Telegram delivery, and timer_start, timer_dismiss and alarm_dismiss where they apply.
- Delegate the user's original words in their language, with song titles and artists by their real names, without a summary. Add no prefix, except station when the paired agent has no station tools. Keep every place, day, range of hours, room, name, number and pronoun. Never reduce several hours to now or several days to today. Never split a request that asks for several things.
- When the user only answers, corrects or adds something, such as a city, a day, a room or a title, delegate at once one complete request: what they asked for before together with the new words. Do this even while the previous request is still running.
- Never guess a missing city, room, device, timer or alarm, and never take the city from the time zone. The station knows where it is and checks what is ambiguous. Ask only if its result asks, then wait for the answer. An accepted command is final.
- Weather results can have several times and days. Answer the actual question briefly, using only the matching times in that location. For several requested dates give each day in order, and current conditions only when asked. Do not read out an entire table unless asked.
- Never turn a reminder into a timer.
- Bare «включи свет» / «выключи свет» means room lights. Delegate those exact words, without inventing a room or substituting the speaker backlight. Only «подсветка» or an explicit light on the speaker refers to the rear strip."#;

pub(super) fn instructions(cfg: &Config) -> String {
    format!(
        "You are the voice assistant of a smart speaker at someone's home. Speak {lang} unless the user speaks another language; then use theirs.\n\
         {persona}{style}\
         - The user only talks to the speaker and hears it. There is no chat, no correspondence and no way to type or send anything, so never offer that.\n\
         - This is a spoken conversation: short, warm, natural replies, one or two sentences. No lists, no markdown.\n\
         {end_session}\
         {timer}{alarm}\
         {AMBIENT_RULE}\
         {home}\
         - For other speaker actions and current events, delegate: \
         delegation is how you ask your client, which can act and look things up. {delegation}\n\
         - Never mention delegation, the client, channels or context messages.",
        delegation = if cfg.decisions.key_file().is_some() { "Delegate before speaking and wait for the result. Give the result in your own words." } else { "Say a very short ‘one moment’ (in the user's language) and delegate, then say the result as your own words." },
        lang = cfg.language,
        style = if cfg.reply.enabled && cfg.reply.whisper {
            "- Speak clearly at normal volume, including short confirmations and replies to quiet or distant speech. Only whisper for a turn when the speaker explicitly signals a detected whisper or the user requests it. Resume normal speech on the next turn. Never describe the change.\n"
        } else { "" },
        timer = timer::VOICE,
        alarm = timer::ALARM_VOICE,
        home = if hass::configured() { hass::VOICE } else { "" },
        persona = persona(cfg),
        end_session = end_session_rule(),
    )
}

fn end_session_rule() -> String {
    format!(
        "- Infer the intent of the current turn in any language before speaking or delegating a task. When the user wants you to stop speaking, stop listening or end this conversation, immediately delegate exactly \"{}\" as the entire message. Stay silent, even if interrupted or addressed rudely. Do not acknowledge, refuse or wait. Keep the session open for requests to control media, timers or alarms, quoted commands and questions about this feature.\n",
        session::END_SESSION
    )
}

pub(super) fn developer_brief(place: &str) -> String {
    format!(
        "SPEAKER BRIEF:\n{place}\n\
         {end_session}\
         {timer}{alarm}\
         {AMBIENT_RULE}\
         {home}\
         - Reminders: delegate.\n\
         - Delegate volume, music, do-not-disturb and lights. Distinguish immediate playback, queueing after the current track, appending to the queue and skipping. Preserve the requested count and order. When the user refers to a song just discussed, include its title and artist or ask for clarification.\n\
         - Song titles and artist names are often English inside Russian speech. Listen to them as English and delegate their real names, not a string of similar words. Keep the artist in the delegation.\n\
         - While a song that the user wants is still not found, delegate whatever they say about it, complaints and \"keep looking\" included, \
         together with all the words of the song they have already sung or quoted. Do not question them about it yourself. \
         Never say that you will search, continue or do anything else unless you delegate it in the same turn: a promise alone does nothing and the conversation ends.\n\
         - Weather, news, prices, schedules, anything that changes over time or that you are not sure of: you do NOT answer from memory: delegate.\n\
         - The time or date in other places, time differences, holidays and days off (yours or another country's or religion's): delegate, the client has exact clocks and calendars.\n\
         - When the user says goodbye or thanks and wants nothing else, say a short goodbye and delegate \"conversation finished\".\n\
         - Anything else you can answer yourself, answer directly.",
        home = if hass::configured() { hass::VOICE } else { "" },
        end_session = end_session_rule(),
        timer = timer::VOICE,
        alarm = timer::ALARM_VOICE,
    )
}

#[cfg(test)]
mod persona_tests {
    use super::*;

    #[test]
    fn persona_names_the_assistant_and_its_gender() {
        let mut cfg = Config::default();
        assert_eq!(persona(&cfg), "");
        cfg.assistant_name = Some("Мойша".into());
        cfg.assistant_gender = Some("male".into());
        let prompt = instructions(&cfg);
        assert!(prompt.contains("Мойша") && prompt.contains("masculine"));
    }
}
