//! The first question to the model: what the request is about. Topic and time
//! are separate choices, so words about time cannot select an operation.
use super::{
    api::{Answer, Intent::*, Selection},
    forecast::{Current, Period, Request, Window},
    open::{self, Answers, Pick, ABSENT},
};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
pub(super) struct Decision {
    pub(super) answers: Vec<Answer>,
}

/// The first answer, taken apart.
#[derive(Debug, PartialEq)]
pub(super) enum Choice {
    Forecast(Selection),
    One(Vec<Pick>),
    /// Two operations, and the word that begins the second one.
    Two(Option<String>),
}

/// One constrained decision. Choice values are actual words from this
/// turn. No vocabulary of places, conjunctions or introductory phrases.
pub(super) struct Plan<'a> {
    pub body: Value,
    phrases: Vec<Vec<&'a str>>,
    previous: Option<Period>,
}

const DELEGATION: &str = "Поручение голосовой модели: ";
const SPOKEN: &str = "Последняя реплика пользователя: ";

pub(super) fn paired(request: &str, spoken: &str) -> String {
    format!("{DELEGATION}{request}\n{SPOKEN}{spoken}")
}

/// The previous exchange of the same conversation. The reply is empty while
/// that request is still being worked on.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Earlier {
    pub user: String,
    pub reply: String,
}

impl Earlier {
    /// The transcript of the new request may already be in the history.
    pub fn last(history: &std::collections::VecDeque<crate::thinker::Turn>) -> Option<Self> {
        let mut turns = history.iter().rev().skip_while(|turn| turn.user);
        let reply = turns.next()?;
        let user = turns.find(|turn| turn.user)?;
        [reply, user]
            .iter()
            .all(|t| crate::routing_log::safe_text(&t.text))
            .then(|| Self {
                user: user.text.clone(),
                reply: reply.text.clone(),
            })
    }

    pub fn question(&self) -> bool {
        self.reply.trim_end().ends_with('?')
    }

    /// Put before the new request. "Музыку" means nothing without the
    /// question it answers, "нет, другая" without what is being corrected.
    pub fn preface(&self) -> String {
        let Self { user, reply } = self;
        if reply.is_empty() {
            return format!("A moment ago the user said: {user}\nThe speaker is still working on it. If the new request only adds a place, a time or a correction to that, together they are one request. Any other request stands alone.\nNew request: ");
        }
        if self.question() {
            return format!("Earlier the user said: {user}\nThe speaker answered with a question: {reply}\nIf the new request answers it, together they are one command: what to do comes from the question or the earlier words, and the answer names what to do it with. For example, the answer X to the question what to turn off means: turn off X. If the earlier words asked for two operations, both are still wanted. A complete new request stands alone.\nNew request: ");
        }
        format!("Earlier the user said: {user}\nThe speaker answered: {reply}\nIf the new request says that this was wrong or names what was meant instead, it repeats the earlier command with the correction. If it is only a time or a place, it asks the earlier question again for that time or place. Any other request stands alone.\nNew request: ")
    }
}

pub(super) fn unlabelled(line: &str) -> &str {
    line.strip_prefix(SPOKEN)
        .or_else(|| line.strip_prefix(DELEGATION))
        .unwrap_or(line)
}

pub(super) fn input(text: &str) -> String {
    match text.split_once(&format!("\n{SPOKEN}")) {
        Some((delegation, spoken)) => format!("User request (primary): {spoken}\nVoice model summary of the same request (can be inaccurate): {}",delegation.strip_prefix(DELEGATION).unwrap_or(delegation)),
        None => text.to_owned(),
    }
}

const FIRST: &str = "city_first";
const LAST: &str = "city_last";
const SECOND: &str = "second_start";
const MULTIPLE: &str = "_multiple";

impl<'a> Plan<'a> {
    pub fn new(text: &'a str, previous: Option<Period>) -> Self {
        let phrases: Vec<Vec<_>> = text
            .lines()
            .rev()
            .map(|line| {
                unlabelled(line)
                    .split(|c: char| !c.is_alphabetic() && !matches!(c, '-' | '’' | '\''))
                    .filter(|s| s.starts_with(char::is_alphabetic))
                    .collect()
            })
            .collect();
        let mut words = Vec::new();
        for word in phrases.iter().flatten() {
            if !words.contains(word) && word.chars().count() <= 64 {
                words.push(*word);
            }
        }
        let mut names: Vec<_> = words
            .into_iter()
            .take(60)
            .map(|w| json!({"value":w}))
            .collect();
        names.push(json!({"value":ABSENT,"description":"No explicit city name."}));
        names.push(json!({"value":MULTIPLE,"description":"Several distinct places or only a country/region."}));
        let input = input(text);
        let input = match previous {
            Some(_) => format!("Previous topic: weather forecast.\n{input}"),
            None => input,
        };
        let sources: Vec<_> = open::TOPICS
            .iter()
            .map(|(value, about)| json!({"value":value,"description":about}))
            .collect();
        let city = |name, boundary| {
            json!({"name":name,"type":"choice",
            "instructions":format!("Select the {boundary} word of the city name for the requested forecast from the input. Copy the exact inflected word. For a one-word city both boundaries are the same word. Use the user's latest correction. If there is no city select _none. Ignore dates, prepositions, countries and regions."),
            "choices":names})
        };
        let mut body = json!({"input":input,"questions":[
            {"name":"source","type":"choice","instructions":"What is the request to a smart speaker about? Judge by meaning: requests can be colloquial, rude, elliptical, misheard, in any word order or language. If there are two requests, the topic of the first one. A place or time alone can continue an earlier forecast.","choices":sources},
            {"name":"period","type":"choice","instructions":"Which day does the user want? Prefer the final utterance to a shortened summary. Use the final correction. For a range or any two or more dates or calendar days select multiple, including a vague request for the coming days. For a single day with multiple parts of the day select that day. For current conditions together with a single day select that day. If only a current reading is requested select now. Without a stated time select unspecified.",
            "choices":[{"value":"now"},{"value":"today"},{"value":"tomorrow"},{"value":"day_after_tomorrow"},{"value":"monday"},{"value":"tuesday"},{"value":"wednesday"},{"value":"thursday"},{"value":"friday"},{"value":"saturday"},{"value":"sunday"},{"value":"multiple"},{"value":"unspecified"},{"value":"other","description":"Outside the upcoming seven days, historical or unknown date"}]},
            {"name":"place","type":"choice","instructions":"Which geographic scope is explicitly requested? Named means an actual city name, same means no explicit location, local means the speaker's own location. A country or region alone needs a city.",
             "choices":[{"value":"named"},{"value":"same"},{"value":"local"},{"value":"region"}]},
            city(FIRST,"first"),city(LAST,"last"),
            {"name":"window","type":"choice","instructions":"What granularity is explicitly requested? If no time of day, duration or range is mentioned always use daily, including current conditions. For several named dates choose dates, even consecutive dates. Choose next_hours only for a duration in hours. For multiple parts of one day choose dayparts. For the next several days choose dates. Use weekend for the upcoming Saturday and Sunday.",
             "choices":[{"value":"daily","description":"No special range or part of day requested."},{"value":"morning"},{"value":"afternoon"},{"value":"evening"},{"value":"dayparts"},{"value":"hourly"},{"value":"weekend"},{"value":"week"},{"value":"dates"},{"value":"next_hours"}]},
            {"name":"current","type":"choice","instructions":"Does the user also want the conditions at the present moment? Include when requesting both current and future conditions. Detailed means current wind or apparent temperature.",
             "choices":[{"value":"none"},{"value":"include"},{"value":"detailed"}]},
            {"name":"length","type":"choice","instructions":"Number of hours if the user asks about a duration in hours, otherwise 0.",
             "choices":(0..=24).map(|n| json!({"value":n.to_string()})).collect::<Vec<_>>()}
        ]});
        body["questions"]
            .as_array_mut()
            .unwrap()
            .extend(open::questions());
        // The model finds the seam, the station cuts the phrase there.
        let mut starts: Vec<Value> = Vec::new();
        for word in phrases.first().into_iter().flatten().take(60) {
            if !starts.iter().any(|w| w["value"] == *word) {
                starts.push(json!({"value":word}));
            }
        }
        starts
            .push(json!({"value":ABSENT,"description":"There is only one operation or question"}));
        body["questions"].as_array_mut().unwrap().push(json!({
            "name":SECOND,"type":"choice",
            "instructions":"If the request has two operations or two questions, or one of each, with which word does the second one begin? Copy the exact word, such as и, а, потом or a verb. A name, politeness, swearing and details of the same operation do not begin a second one.",
            "choices":starts}));
        Self {
            body,
            phrases,
            previous,
        }
    }

    pub fn ask(&mut self, question: serde_json::Value) {
        if let Some(asked) = self.body["questions"].as_array_mut() {
            asked.push(question);
        }
    }

    /// The name must be a phrase that was actually said.
    fn city(&self, first: &str, last: &str) -> Option<String> {
        self.phrases.iter().find_map(|words| {
            let (start, end) = words.iter().enumerate().find_map(|(i, w)| {
                let near = &mut words[i..].iter().take(5);
                let end = (*w == first).then(|| near.position(|w| *w == last))??;
                Some((i, i + end))
            })?;
            Some(words[start..=end].join(" ")).filter(|name| ls_ipc::valid_place_name(name))
        })
    }

    pub fn read(&self, reply: Decision) -> Result<Answers, &'static str> {
        let asked = self.body["questions"].as_array().ok_or("invalid_answer")?;
        Answers::read(asked, reply.answers)
    }

    /// `one`: the second request turned out to be a part of the only one.
    pub fn select(&self, answers: &Answers, one: bool) -> Result<Choice, &'static str> {
        let source = answers.get("source");
        let title = answers.title(source);
        // A day of the forecast is not another request: "А в воскресенье".
        let weather = matches!(source, "weather" | "rain_protection") && !title;
        // The two answers can disagree. The halves are checked on their own.
        let seam = Some(answers.get(SECOND)).filter(|w| !matches!(*w, "" | ABSENT));
        let seam = seam.filter(|_| !one && !weather);
        let two = answers.two()? && !(one && title);
        if two || seam.is_some() {
            // Do not answer just a half of a double question.
            if weather {
                return Err("other");
            }
            return if answers.wanted() {
                Ok(Choice::Two(seam.map(str::to_owned)))
            } else {
                Err("other")
            };
        }
        if weather {
            return self.forecast(answers).map(Choice::Forecast);
        }
        let intent = if title {
            NamedPlay
        } else {
            answers.operation(source, "")?
        };
        if !open::read(intent) && (answers.delayed(intent, "") || !answers.wanted()) {
            return Err("other");
        }
        let day = match answers.get("period") {
            _ if !matches!(intent, Alarms | AlarmNext) => None,
            "unspecified" | "now" => None,
            day => Some(period(day).ok_or("unsupported_period")?),
        };
        let pick = |room| Pick {
            intent,
            room,
            titled: title,
            day,
        };
        let mut picks = vec![pick(answers.place(intent, "room")?)];
        if matches!(
            intent,
            LightsOn | LightsOff | AdjustLights | LightState | Indoor
        ) {
            picks.extend(answers.second_room()?.map(pick));
        }
        Ok(Choice::One(picks))
    }

    fn forecast(&self, answers: &Answers) -> Result<Selection, &'static str> {
        let rain = answers.get("source") == "rain_protection";
        // A contradiction about the place requires clarification. It must
        // never turn into a lookup for the previous city or the local one.
        let (scope, city) = match (answers.get("place"), answers.get(FIRST), answers.get(LAST)) {
            (scope @ ("same" | "local"), ABSENT, ABSENT) => (scope, None),
            ("named", a, b) => match self.city(a, b) {
                Some(name) => ("named", Some(name)),
                None => ("region", None),
            },
            _ => ("region", None),
        };
        let (day, window) = (answers.get("period"), answers.get("window"));
        let same_period = day == "unspecified" && self.previous.is_some();
        let calendar = period(day);
        let previous = self.previous.filter(|_| same_period);
        let mut request = Request::new(city, previous.or(calendar).unwrap_or(Period::Now));
        request.scope(scope);
        let count = answers.get("length").parse::<u8>().unwrap_or(0);
        let whole_week = !calendar.is_some_and(Period::named);
        // Never collapse several dates to a single "best" day. The voice
        // still has the full utterance and can select from local dated rows.
        let range = match window {
            // The interval classifier may recognise a weekend inside a
            // larger set (e.g. Friday plus the weekend). Preserve every date.
            _ if matches!(day, "multiple" | "other") => Some(Window::Outlook),
            "next_hours" if count > 0 => Some(Window::NextHours(count)),
            // "В ближайшие часы"
            "next_hours" => Some(Window::Hourly),
            "weekend" if whole_week => Some(Window::Weekend),
            "week" if whole_week => Some(Window::Week),
            "morning" => Some(Window::Morning),
            "afternoon" => Some(Window::Afternoon),
            "evening" => Some(Window::Evening),
            "hourly" => Some(Window::Hourly),
            "dayparts" => Some(Window::Dayparts),
            _ if day.is_empty() || window == "dates" => Some(Window::Outlook),
            _ => None,
        };
        if let Some(window) = range {
            if !window.hourly() {
                request.period = Period::Today;
            }
            request.set_window(window).ok_or("unsupported_period")?;
        }
        request.current = match answers.get("current") {
            "detailed" => Some(Current::Detailed),
            "include" if request.period != Period::Now => Some(Current::Include),
            _ if range == Some(Window::Outlook) => Some(Current::Include),
            _ => None,
        };
        if rain && range.is_none_or(|w| w.single_part()) {
            request.for_rain_protection();
        }
        Ok(Selection::Forecast {
            request,
            same_period,
        })
    }
}

fn period(day: &str) -> Option<Period> {
    serde_json::from_value(json!(day)).ok()
}
