//! Small Russian forecast vocabulary. The transcript is a stream of arbitrary
//! UTF-8 fragments, including split words and punctuation attached to a word.
use super::Scene;

pub(super) fn weather_request(text: &str) -> bool {
    let lower = text.to_lowercase().replace('ё', "е");
    let mut words = lower.split(|c: char| !c.is_alphabetic());
    let media = [
        "песню",
        "песня",
        "трек",
        "музыку",
        "альбом",
        "шум",
        "звуки",
        "song",
        "lyrics",
    ];
    if words.clone().any(|w| media.contains(&w)) {
        return false;
    }
    let weather = [
        "погода",
        "погоду",
        "погоде",
        "погоды",
        "погодой",
        "погодка",
        "осадки",
        "осадков",
        "зонт",
        "зонтик",
        "дождь",
        "дождя",
        "снег",
        "снегопад",
        "ливень",
        "гроза",
        "ветрено",
        "заморозки",
        "пасмурно",
        "облачно",
        "солнечно",
        "туман",
        "weather",
        "rain",
        "snow",
        "umbrella",
    ];
    words.any(|w| weather.contains(&w))
        || [
            "на улице",
            "за окном",
            "температура воздуха",
            "прогноз температур",
            "какая температура",
            "какая сейчас температура",
            "temperature outside",
            "outdoor temperature",
            "сколько градусов",
        ]
        .iter()
        .any(|s| lower.contains(s))
}

#[derive(Default)]
pub(super) struct Words {
    tokens: Vec<(u64, String)>,
    in_word: bool,
    bytes: usize,
}

impl Words {
    pub fn append(&mut self, part: &str, at: u64) {
        // Bound memory and rescanning even for a malformed or very long turn.
        self.bytes = self.bytes.saturating_add(part.len());
        if self.bytes > 4096 {
            return;
        }
        for c in part.to_lowercase().replace('ё', "е").chars() {
            if c.is_alphanumeric() {
                if !self.in_word {
                    self.tokens.push((at, String::new()));
                }
                self.tokens.last_mut().unwrap().1.push(c);
                self.in_word = true;
            } else {
                self.in_word = false;
                match c {
                    '−' | '-' => self.tokens.push((at, "-".into())),
                    '+' | '°' => self.tokens.push((at, c.into())),
                    ',' | '.' | '!' | '?' | ';' | ':' => self.tokens.push((at, ".".into())),
                    _ => {}
                }
            }
        }
    }

    pub fn scenes<'a>(
        &'a self,
        plan: Option<&'a [Scene]>,
    ) -> impl Iterator<Item = (u64, Scene)> + 'a {
        self.tokens
            .iter()
            .enumerate()
            .filter_map(move |(i, (at, _))| {
                if let Some(value) = self.temperature(i, plan.unwrap_or_default()) {
                    return Some((*at, Scene::Temperature(value)));
                }
                let mut condition = self.condition(i)?;
                if self.negated(i) {
                    return None;
                }
                // The complete forecast disambiguates "облачно с прояснениями"
                // and negatives like "дождя не будет" before their suffix arrives.
                if let Some(plan) = plan {
                    if condition == Scene::Cloud && !plan.contains(&Scene::Cloud) {
                        condition = Scene::PartlyCloudy;
                    }
                    if !plan.contains(&condition) {
                        return None;
                    }
                }
                Some((*at, condition))
            })
    }

    fn condition(&self, i: usize) -> Option<Scene> {
        let prev = self.word(i.wrapping_sub(1));
        Some(match self.word(i) {
            "малооблачно" | "малооблачная" | "прояснения" => {
                Scene::PartlyCloudy
            }
            "прояснениями" if self.word(i.wrapping_sub(2)) != "облачно" => {
                Scene::PartlyCloudy
            }
            "облачность" | "облачно" | "облачная"
                if matches!(prev, "переменная" | "небольшая" | "частично")
                    || self.word(i + 1) == "с" && self.word(i + 2) == "прояснениями" =>
            {
                Scene::PartlyCloudy
            }
            "пасмурно"
            | "пасмурная"
            | "облачно"
            | "облачность"
            | "облака"
            | "облачная"
            | "cloudy"
            | "overcast" => Scene::Cloud,
            "ясно" | "ясная" | "солнечно" | "солнечная" | "солнце" | "безоблачно" | "sunny" => {
                Scene::Sun
            }
            "дождь" | "дожди" | "дождя" | "дождей" | "дождиком" | "дождик" | "дождем"
            | "дождливо" | "ливень" | "ливни" | "морось" | "моросит" | "rain" | "rainy"
            | "showers" => Scene::Rain,
            "снег" | "снега" | "снегом" | "снегопад" | "снежно" | "snow" | "snowy" => {
                Scene::Snow
            }
            "гроза" | "гроз" | "грозы" | "грозой" | "грозами" | "молнии" | "thunderstorm" => {
                Scene::Thunder
            }
            "туман" | "туманно" | "дымка" | "fog" | "foggy" => Scene::Fog,
            "ветер" | "ветрено" | "ветреная" | "windy" => Scene::Wind,
            _ => return None,
        })
    }

    fn word(&self, i: usize) -> &str {
        self.tokens.get(i).map_or("", |(_, word)| word.as_str())
    }

    fn negated(&self, i: usize) -> bool {
        self.tokens[..i]
            .iter()
            .rev()
            .take(4)
            .take_while(|(_, w)| !matches!(w.as_str(), "." | "но" | "а" | "и"))
            .any(|(_, w)| {
                matches!(
                    w.as_str(),
                    "без" | "нет" | "ни" | "не" | "никаких" | "no" | "without"
                )
            })
            || matches!(
                self.word(i + 1),
                "нет" | "не" | "исключен" | "маловероятен" | "маловероятны"
            )
    }

    fn temperature(&self, i: usize, plan: &[Scene]) -> Option<i8> {
        let sign = |w: &str| match w {
            "минус" | "-" | "minus" => Some(-1),
            "плюс" | "+" | "plus" => Some(1),
            _ => None,
        };
        let word = self.word(i);
        let signed = sign(word);
        let prev = self.word(i.wrapping_sub(1));
        if word == "-" && number(prev).is_some() {
            return None; // a range, not a negative temperature
        }
        let start = i + usize::from(signed.is_some());
        if signed.is_none() && (sign(prev).is_some() || is_tens(prev)) {
            return None;
        }
        // The only safe early guess is a single temperature with a matching
        // spoken sign. In particular, never guess which day's high was meant.
        let hint = || {
            let sign = signed?;
            if word == "-" {
                return None;
            }
            let mut temps = plan.iter().filter_map(|s| match s {
                Scene::Temperature(n) => Some(*n),
                _ => None,
            });
            temps
                .next()
                .filter(|n| n.signum() == sign && temps.next().is_none())
        };
        let first = self.word(start);
        let Some(mut n) = number(first) else {
            // A word like "восемь" can still be arriving as "вос" + "емь".
            return if first.is_empty()
                || (self.in_word
                    && start + 1 == self.tokens.len()
                    && first.chars().all(char::is_alphabetic))
            {
                hint()
            } else {
                None
            };
        };
        let mut end = start + 1;
        if is_tens(first) {
            if let Some(unit @ 1..=9) = number(self.word(end)) {
                n += unit;
                end += 1;
            } else if self.word(end).is_empty() || (self.in_word && end + 1 == self.tokens.len()) {
                return hint().filter(|v| v.abs() / 10 == n / 10);
            }
        }
        if signed.is_none() && !degree(self.word(end)) {
            // In "днём около восемнадцати градусов, ночью около десяти"
            // the unit is shared. Never treat a following unit of wind or
            // time as degrees. A planned value can precede its spoken unit.
            let period = |s: &str| matches!(s, "утром" | "днем" | "вечером" | "ночью");
            let in_range = matches!(prev, "от" | "до" | "около" | "примерно");
            let next = self.word(end);
            let shared = (next == "." || period(next))
                && (period(self.word(i.wrapping_sub(2))) || period(next))
                && self.tokens[..i]
                    .iter()
                    .rev()
                    .take(10)
                    .take_while(|(_, s)| !matches!(s.as_str(), "ветер" | "влажность" | "осадки"))
                    .any(|(_, s)| degree(s) || s == "температура");
            let planned = next.is_empty() && plan.contains(&Scene::Temperature(n));
            if !in_range || !(shared || planned) {
                return None;
            }
        }
        if end == self.tokens.len() && self.in_word && n < 10 {
            // A lone digit can still grow into "+12", "пять" into "пятьдесят".
            return hint().filter(|v| v.abs() == n || v.abs() / 10 == n);
        }
        let frost = self.word(end) == "мороза" || self.word(end + 1) == "мороза";
        Some(n * signed.unwrap_or(if frost { -1 } else { 1 }))
    }
}

fn degree(w: &str) -> bool {
    matches!(
        w,
        "°" | "градус"
            | "градуса"
            | "градусов"
            | "тепла"
            | "мороза"
            | "degrees"
            | "degree"
    )
}

fn is_tens(w: &str) -> bool {
    !w.is_ascii() && number(w).is_some_and(|n| n >= 20 && n % 10 == 0)
}

fn number(w: &str) -> Option<i8> {
    Some(match w {
        "ноль" | "нуль" | "нуля" => 0,
        "один" | "одна" | "одного" | "одной" => 1,
        "два" | "две" | "двух" => 2,
        "три" | "трех" => 3,
        "четыре" | "четырех" => 4,
        "пять" | "пяти" => 5,
        "шесть" | "шести" => 6,
        "семь" | "семи" => 7,
        "восемь" | "восьми" => 8,
        "девять" | "девяти" => 9,
        "десять" | "десяти" => 10,
        "одиннадцать" | "одиннадцати" => 11,
        "двенадцать" | "двенадцати" => 12,
        "тринадцать" | "тринадцати" => 13,
        "четырнадцать" | "четырнадцати" => 14,
        "пятнадцать" | "пятнадцати" => 15,
        "шестнадцать" | "шестнадцати" => 16,
        "семнадцать" | "семнадцати" => 17,
        "восемнадцать" | "восемнадцати" => 18,
        "девятнадцать" | "девятнадцати" => 19,
        "двадцать" | "двадцати" => 20,
        "тридцать" | "тридцати" => 30,
        "сорок" | "сорока" => 40,
        "пятьдесят" | "пятидесяти" => 50,
        "шестьдесят" | "шестидесяти" => 60,
        "семьдесят" | "семидесяти" => 70,
        "восемьдесят" | "восьмидесяти" => 80,
        "девяносто" | "девяноста" => 90,
        _ => w.parse::<i8>().ok().filter(|v| (0..=99).contains(v))?,
    })
}
