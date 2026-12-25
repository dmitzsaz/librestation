//! Small Russian forecast vocabulary. The transcript is a stream of arbitrary
//! UTF-8 fragments, including split words and punctuation attached to a word.
use super::{Plan, Readings, Scene};
use std::ops::Range;

#[derive(Clone, Copy, PartialEq)]
enum Label {
    Humidity,
    Temperature,
    Other,
    Unspecified,
}

pub(super) fn mentions_humidity(text: &str) -> bool {
    text.to_lowercase()
        .split(|c: char| !c.is_alphabetic())
        .any(humidity_word)
}

fn humidity_word(word: &str) -> bool {
    matches!(word, "влажность" | "влажности" | "влажностью" | "humidity")
}

fn percent_unit(word: &str) -> bool {
    matches!(
        word,
        "%" | "процент" | "процента" | "процентов" | "проценты" | "percent"
    )
}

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
        "холоднее",
        "холодно",
        "теплее",
        "жарче",
        "жарко",
        "мороз",
        "морозы",
        "похолодает",
        "потеплеет",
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
    decimal_point: bool,
    bytes: usize,
}

impl Words {
    pub(super) fn lexical(&self) -> impl Iterator<Item = (u64, &str)> {
        self.tokens
            .iter()
            .filter_map(|(at, w)| (!matches!(w.as_str(), "." | ":")).then_some((*at, w.as_str())))
    }

    pub(super) fn unfinished(&self) -> bool {
        self.in_word
    }

    pub fn answer(answer: &str) -> Self {
        let mut words = Self::default();
        words.append(answer, 0);
        words.append(".", 0);
        words
    }

    pub fn append(&mut self, part: &str, at: u64) {
        // Bound memory and rescanning even for a malformed or very long turn.
        self.bytes = self.bytes.saturating_add(part.len());
        if self.bytes > 4096 {
            return;
        }
        for c in part.to_lowercase().replace('ё', "е").chars() {
            // Join 12,5 and 12.5 even across fragments, but keep the comma
            // in "12, затем" as a clause boundary.
            let decimal = self.decimal_point && c.is_ascii_digit();
            self.decimal_point = matches!(c, ',' | '.')
                && self.in_word
                && self
                    .tokens
                    .last()
                    .is_some_and(|(_, w)| w.bytes().all(|b| b.is_ascii_digit()));
            if decimal {
                self.tokens.pop();
                self.tokens.last_mut().unwrap().1.push('.');
                self.in_word = true;
            }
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
                    '+' | '°' | '%' | ':' => self.tokens.push((at, c.into())),
                    ',' | '.' | '!' | '?' | ';' => self.tokens.push((at, ".".into())),
                    _ => {}
                }
            }
        }
    }

    pub fn scenes<'a>(
        &'a self,
        plan: Option<&'a Plan>,
        humidity_query: bool,
    ) -> impl Iterator<Item = (u64, Scene)> + 'a {
        let (forecast, home): (&[Scene], _) = match plan {
            Some(Plan::Home(values)) => (&[], Some(values)),
            // For a paraphrase, require the spoken value. Never predict a
            // model cue from a sign or a prefix of a number.
            Some(Plan::Directed(script)) => (&[], script.home.as_ref()),
            Some(Plan::Forecast(values)) => (values, None),
            None => (&[], None),
        };
        self.tokens
            .iter()
            .enumerate()
            .filter_map(move |(i, (at, _))| {
                let measurement = self.measurement(i, forecast, home, humidity_query);
                if measurement.is_some() || home.is_some() {
                    return measurement;
                }
                let mut condition = self.condition(i)?;
                if self.negated(i) {
                    return None;
                }
                // The complete forecast disambiguates "облачно с прояснениями"
                // and negatives like "дождя не будет" before their suffix arrives.
                if let Some(Plan::Forecast(plan)) = plan {
                    if condition == Scene::Cloud && !plan.contains(&Scene::Cloud) {
                        condition = Scene::PartlyCloudy;
                    }
                    // The voice can replace an unfamiliar weather term with
                    // an explicit observation. A bare "снега" may still be
                    // followed by "не будет", so keep the guard for it.
                    let falling = matches!(condition, Scene::Snow | Scene::Rain)
                        && matches!(
                            self.word(i.wrapping_sub(1)),
                            "идет" | "идут" | "падает" | "выпадает" | "выпадают" | "сыплет"
                        );
                    if !plan.contains(&condition) && !falling {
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
            "снежные" | "снежных" | "снежными"
                if matches!(
                    self.word(i + 1),
                    "зерна" | "зерен" | "зернами" | "хлопья" | "хлопьев" | "хлопьями"
                ) =>
            {
                Scene::Snow
            }
            "снежная" | "снежной" | "снежную"
                if matches!(
                    self.word(i + 1),
                    "крупа" | "крупы" | "крупой" | "крупу" | "метель"
                ) =>
            {
                Scene::Snow
            }
            "снег" | "снега" | "снегом" | "снегопад" | "снежно" | "метель" | "вьюга" | "пурга"
            | "град" | "snow" | "snowy" | "sleet" => Scene::Snow,
            "осадки" | "осадками" | "precipitation" => Scene::Precipitation,
            "гроза" | "гроз" | "грозы" | "грозой" | "грозами" | "молнии" | "thunderstorm" => {
                Scene::Thunder
            }
            "туман" | "туманно" | "дымка" | "тумана" | "fog" | "foggy" => {
                Scene::Fog
            }
            "ветер" | "ветра" | "ветрено" | "ветреная" | "windy" => {
                Scene::Wind
            }
            _ => return None,
        })
    }

    fn word(&self, i: usize) -> &str {
        self.tokens.get(i).map_or("", |(_, word)| word.as_str())
    }

    fn negated(&self, i: usize) -> bool {
        let genitive = |j: usize| {
            matches!(
                self.word(j),
                "осадков"
                    | "дождя"
                    | "дождей"
                    | "снега"
                    | "гроз"
                    | "грозы"
                    | "тумана"
                    | "ветра"
            )
        };
        // Genitives joined by "и" share one negation: "без дождя и снега".
        let same_clause = |j: &usize| match self.word(*j) {
            "." | "но" | "а" => false,
            "и" => genitive(j.wrapping_sub(1)) && genitive(j + 1),
            _ => true,
        };
        // "Не исключён дождь" means that rain is possible.
        let excluded = |j: usize| {
            matches!(
                self.word(j),
                "исключен" | "исключена" | "исключено" | "исключены"
            )
        };
        let denied = |j: usize| match self.word(j) {
            "нет" => true,
            "не" => !excluded(j + 1),
            w => {
                w.starts_with("маловероят") || (excluded(j) && self.word(j.wrapping_sub(1)) != "не")
            }
        };
        (i.saturating_sub(4)..i)
            .rev()
            .take_while(same_clause)
            .any(|j| {
                denied(j) || matches!(self.word(j), "без" | "ни" | "никаких" | "no" | "without")
            })
            || (i + 1..i + 5).take_while(same_clause).any(denied)
    }

    // A value without a unit is common in speech, especially after "ощущается"
    // and when a degree unit was already given. Keep context within one clause.
    fn temperature_context(&self, i: usize) -> bool {
        for (_, word) in self.tokens[..i].iter().rev().take(7) {
            match word.as_str() {
                "."
                | ":"
                | "влажность"
                | "давление"
                | "осадков"
                | "осадки"
                | "ветер"
                | "ветра"
                | "порывы"
                | "порывами"
                | "скорость"
                | "вероятность"
                | "видимость"
                | "дождь"
                | "снег" => break,
                "температура"
                | "температуры"
                | "потеплеет"
                | "похолодает"
                | "потепление"
                | "похолодание"
                | "прогреется"
                | "понизится"
                | "поднимется"
                | "опустится"
                | "ощущается"
                | "ощущениям"
                | "ощущаться"
                | "ощущению"
                | "ощущаются"
                | "максимум"
                | "минимум"
                | "ночью"
                | "утром"
                | "днем"
                | "вечером"
                | "сейчас"
                | "завтра"
                | "сегодня" => return true,
                _ => {}
            }
        }
        false
    }

    // Spoken fractions include "две целых и четыре десятых" and
    // "двадцать два и четыре". Return the position of the fractional digit.
    fn fraction(&self, end: &mut usize, home: bool) -> Option<(i8, usize)> {
        let mut i = *end;
        if self.word(i) == "с" && self.word(i + 1) == "половиной" {
            *end += 2;
            return Some((5, i + 1));
        }
        match self.word(i) {
            "целая" | "целых" | "целую" => {
                i += 1;
                i += usize::from(self.word(i) == "и");
            }
            "и" if home || matches!(self.word(i + 2), "десятых" | "десятая" | "десятую") =>
            {
                i += 1;
            }
            "запятая" | "точка" => i += 1,
            _ => return None,
        }
        let digit @ 0..=9 = number(self.word(i))? else {
            return None;
        };
        *end = i
            + 1
            + usize::from(matches!(
                self.word(i + 1),
                "десятых" | "десятая" | "десятую"
            ));
        Some((digit, i))
    }

    // Keep an unrelated percent in the same reply (e.g. sensor battery)
    // from showing up as humidity, even if the numeric values coincide.
    fn reading_label(&self, i: usize) -> Label {
        let mut label = Label::Unspecified;
        for (_, word) in self.tokens[..i].iter().rev().take(7) {
            match word.as_str() {
                "." | "а" | "и" | "но" => break,
                w if percent_unit(w) || degree(w) => break,
                w if humidity_word(w) && label == Label::Unspecified => label = Label::Humidity,
                "температура" | "temperature" if label == Label::Unspecified => {
                    label = Label::Temperature
                }
                "шанс"
                | "вероятность"
                | "вероятностью"
                | "осадков"
                | "дождя"
                | "облачность"
                | "облачности"
                | "облаками"
                | "давление"
                | "ветер"
                | "порывы"
                | "порывами"
                | "скорость"
                | "chance"
                | "probability"
                | "cloud"
                | "rain"
                    if label == Label::Unspecified =>
                {
                    return Label::Other
                }
                "заряд"
                | "заряда"
                | "батарея"
                | "батареи"
                | "батарейки"
                | "аккумулятора"
                | "яркость"
                | "мощность"
                | "задано"
                | "цель"
                | "целевая"
                | "целевую"
                | "заданная"
                | "установлена"
                | "установлено"
                | "battery"
                | "target" => return Label::Other,
                _ => {}
            }
        }
        label
    }

    fn home_scene(
        &self,
        span: Range<usize>,
        last_digit: usize,
        signed: bool,
        scene: Scene,
        readings: &Readings,
    ) -> Option<(u64, Scene)> {
        let start = span.start + usize::from(signed);
        let first = self.word(start);
        let next = self.word(span.end);
        let label = self.reading_label(span.start);
        let tenths = scene.tenths()?;
        let whole = tenths / 10;
        let unfinished = next.is_empty() || self.decimal_point;
        let tens = is_tens(first) && span.end == start + 1;
        let bare = matches!(next, "" | ".");
        let percent = percent_unit(next)
            || (label == Label::Humidity
                && self.in_word
                && span.end + 1 == self.tokens.len()
                && ("процентов".starts_with(next) || "percent".starts_with(next)));

        if label == Label::Other {
            return None;
        }
        if percent || (bare && label == Label::Humidity) {
            if signed || label == Label::Temperature || !(0..=1000).contains(&tenths) {
                return None;
            }
            let value = ((tenths + 5) / 10) as u8;
            // "сорок" can still grow into "сорок пять".
            if (unfinished || next == "п")
                && readings.humidity.iter().any(|&v| {
                    v != value
                        && ((tens && v / 10 == value / 10)
                            || (first.is_ascii() && v.to_string().starts_with(first)))
                })
            {
                return None;
            }
            // In a short reply without "влажность", the unit is what
            // identifies the number. Its first fragment can be much later.
            let cue = if label == Label::Unspecified {
                span.end
            } else {
                last_digit
            };
            return readings
                .humidity
                .contains(&value)
                .then_some((self.tokens[cue].0, Scene::Humidity(value)));
        }

        if !(degree(next) || bare) || !readings.temperatures.contains(&tenths) {
            return None;
        }
        // Wait for the unit if a number could denote either measurement.
        if next.is_empty()
            && label == Label::Unspecified
            && !signed
            && readings.humidity.contains(&(whole as u8))
        {
            return None;
        }
        // In a multi-room answer "двадцать" may still grow into
        // "двадцать два", or "22," into "22,4".
        if tenths % 10 == 0
            && unfinished
            && readings
                .temperatures
                .iter()
                .any(|&v| v != tenths && (v / 10 == whole || (tens && v / 100 == whole / 10)))
        {
            return None;
        }
        // A long fraction can outlast the late-mark window. Align measured
        // values with the last digit, once we can check the entire number.
        Some((self.tokens[last_digit].0, scene))
    }

    // Return the token that identifies a forecast percentage as humidity.
    // Other percentages (rain probability, cloud cover) can be identical.
    fn humidity_cue(
        &self,
        span: Range<usize>,
        last_digit: usize,
        label: Label,
        value: u8,
        plan: &[Scene],
        humidity_query: bool,
    ) -> Option<usize> {
        let next = self.word(span.end);
        let humidity = Scene::Humidity(value);
        if label == Label::Humidity {
            let complete = percent_unit(next)
                || (next == "." && !self.decimal_point)
                || (next.starts_with("пр") && "процентов".starts_with(next));
            // "восемьдесят п..." could still be either "восемьдесят
            // процентов" or "восемьдесят пять". Wait if both are possible.
            let unambiguous = plan.contains(&humidity)
                && !plan
                    .iter()
                    .any(|s| matches!(s, Scene::Humidity(_) if *s != humidity));
            return (complete || (unambiguous && matches!(next, "" | "п"))).then_some(last_digit);
        }
        if label != Label::Unspecified {
            return None;
        }
        // "80 процентов влажности" or a short humidity-only answer.
        if humidity_word(self.word(span.end + 1)) {
            return Some(span.end + 1);
        }
        let short = (humidity_query || plan == [humidity])
            && self.tokens[..span.start].iter().all(|(_, w)| {
                matches!(
                    w.as_str(),
                    "сейчас" | "около" | "примерно" | "там" | "на" | "улице"
                )
            })
            && matches!(self.word(span.end + 1), "" | ".");
        short.then_some(span.end)
    }

    fn measurement(
        &self,
        i: usize,
        plan: &[Scene],
        home: Option<&Readings>,
        humidity_query: bool,
    ) -> Option<(u64, Scene)> {
        let at = self.tokens[i].0;
        let sign = |w: &str| match w {
            "минус" | "-" | "minus" => Some(-1),
            "плюс" | "+" | "plus" => Some(1),
            _ => None,
        };
        let word = self.word(i);
        let signed = sign(word);
        let prev = self.word(i.wrapping_sub(1));
        let after_clock = word == "-" && self.word(i.wrapping_sub(2)) == ":";
        if word == "-"
            && !after_clock
            && (prev.starts_with(|c: char| c.is_ascii_digit()) || number(prev).is_some())
        {
            return None; // a range or a date, not a negative temperature
        }
        // The digit in "два запятая четыре" belongs to the preceding number.
        let fractional = matches!(prev, "целая" | "целых" | "целую" | "запятая" | "точка")
            && number(self.word(i.wrapping_sub(2))).is_some();
        if signed.is_none() && (fractional || sign(prev).is_some() || is_tens(prev)) {
            return None;
        }
        // "Десять градусов ниже нуля" gives the direction, not another reading.
        if matches!(prev, "выше" | "ниже") && degree(self.word(i.wrapping_sub(2))) {
            return None;
        }
        let start = i + usize::from(signed.is_some());
        let token = self.word(start);
        let (first, decimal) = token.split_once('.').unwrap_or((token, ""));
        let whole = match first {
            "сто" | "ста" | "100" => Some(100),
            _ => number(first),
        };
        let Some(mut n) = whole else {
            // The sign may arrive well before the number. Only infer a value
            // when the forecast has a single possible temperature of this sign.
            let sign = signed?;
            if home.is_some()
                || word == "-"
                || !(first.is_empty()
                    || (self.in_word
                        && start + 1 == self.tokens.len()
                        && first.chars().all(char::is_alphabetic)))
            {
                return None;
            }
            return Some((at, unique_temperature(plan, |v| v.signum() == sign)?));
        };
        if home.is_none() && signed.is_none() && prev == "на" {
            return None; // "на пять градусов теплее" is a change, not a temperature
        }
        let mut end = start + 1;
        let label = self.reading_label(i);
        let context = self.temperature_context(i);
        let multiplier = signed.unwrap_or(1);
        if is_tens(first) {
            if let Some(unit @ 1..=9) = number(self.word(end)) {
                n += unit;
                end += 1;
            } else if home.is_none()
                && !matches!(label, Label::Humidity | Label::Other)
                && (self.word(end).is_empty() || (self.in_word && end + 1 == self.tokens.len()))
            {
                // "двадцати" can be the start of "двадцати четырёх".
                // Wait for the unit unless the plan resolves the ambiguity.
                if signed.is_none() && !context {
                    return None;
                }
                return Some((
                    at,
                    unique_temperature(plan, |v| v * multiplier / 10 == n / 10)?,
                ));
            }
        }
        let (fraction, last_digit) = decimal
            .bytes()
            .next()
            .map(|b| ((b - b'0') as i8, start))
            .or_else(|| self.fraction(&mut end, home.is_some()))
            .unwrap_or((0, end - 1));
        let next = self.word(end);
        if after_clock && !degree(next) {
            return None; // "14:00-16:00"
        }
        // "От десяти до пяти градусов мороза" names the unit once, after the upper end.
        let range = prev == "от" && next == "до";
        let unit = (end..end + 4)
            .take_while(|&j| range && self.word(j) != ".")
            .find(|&j| degree(self.word(j)))
            .unwrap_or(end);
        // The sign can follow the number: "мороза" or "ниже нуля".
        let frost = (unit..unit + 2)
            .find(|&j| self.word(j) == "мороза")
            .or_else(|| {
                (self.word(unit + 1) == "ниже" && self.word(unit + 2) == "нуля").then_some(unit + 2)
            });
        let sign = signed.unwrap_or(if frost.is_some() { -1 } else { 1 });
        let value = n * sign;
        let scene = if fraction == 0 {
            Scene::Temperature(value)
        } else {
            Scene::Tenths(i16::from(value) * 10 + i16::from(sign) * i16::from(fraction))
        };
        if let Some(readings) = home {
            return self.home_scene(i..end, last_digit, signed.is_some(), scene, readings);
        }
        if percent_unit(next) || (label == Label::Humidity && !degree(next)) {
            if signed.is_some() || (n == 100 && fraction > 0) {
                return None;
            }
            let value = n as u8 + u8::from(fraction >= 5);
            let cue = self.humidity_cue(i..end, last_digit, label, value, plan, humidity_query)?;
            return Some((self.tokens[cue].0, Scene::Humidity(value)));
        }
        // An unfinished cloud cover or precipitation probability can
        // share the first digits of a later temperature in the plan.
        if n == 100 || (label == Label::Other && signed.is_none() && next.is_empty()) {
            return None;
        }
        let planned = plan.contains(&scene);
        // A trailing sign ("... градус мороза") can arrive long after
        // the number. Do not commit the opposite of the complete answer.
        if signed.is_none()
            && frost.is_none()
            && !planned
            && plan
                .iter()
                .any(|s| s.tenths() == scene.tenths().map(|n| -n))
        {
            return None;
        }
        let at = if let Some(j) = frost {
            self.tokens[j].0
        } else if fraction != 0 {
            self.tokens[last_digit].0
        } else {
            at
        };
        if signed.is_none()
            && !degree(self.word(unit))
            && !(range && planned && label != Label::Other)
        {
            let boundary = matches!(next, "." | "утром" | "днем" | "вечером" | "ночью");
            let around_zero =
                n == 0 && matches!(prev, "около" | "до" | "выше" | "ниже" | "примерно");
            let described = context || around_zero;
            if !boundary && !next.is_empty() {
                return None; // e.g. "до семи метров", "в 12:00", "около 80%"
            }
            if !described
                && !(planned && matches!(prev, "примерно" | "около" | "до" | "как" | "от"))
            {
                return None;
            }
            if next.is_empty() && !planned {
                return None;
            }
        }
        if fraction == 0 && !planned && (next.is_empty() || next == "с" || self.decimal_point) {
            if let Some(prediction @ Scene::Tenths(_)) = unique_temperature(plan, |v| v == value) {
                return Some((at, prediction));
            }
        }
        if fraction == 0 && end == self.tokens.len() && self.in_word && n < 10 {
            // A partial digit can grow into "+12", "пять" into "пятьдесят".
            // Avoid waiting for punctuation after an unambiguous final word.
            return unique_temperature(plan, |v| {
                v == value
                    || (n != 0
                        && v.signum() == multiplier
                        && v.abs() / 10 == n
                        && (first.is_ascii() || v.abs() % 10 == 0))
            })
            .map(|scene| (at, scene));
        }
        Some((at, scene))
    }
}

fn unique_temperature(plan: &[Scene], matches: impl Fn(i8) -> bool) -> Option<Scene> {
    let mut candidates = plan
        .iter()
        .copied()
        .filter(|s| s.degrees().is_some_and(&matches));
    let first = candidates.next()?;
    candidates.all(|n| n == first).then_some(first)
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
