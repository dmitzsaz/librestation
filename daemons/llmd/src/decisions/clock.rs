//! Timers and alarms, and the durations spoken in words.
use jiff::civil::Time;

#[derive(Debug, PartialEq)]
pub(super) enum Clock {
    Start(u64),
    Cancel(Option<u64>),
    Remaining(Option<u64>),
    Delete(Time),
    Repeat(Time, &'static [&'static str]),
    Set {
        time: Time,
        date: Option<&'static str>,
    },
    Edit {
        from: Option<Time>,
        change: Change,
    },
}

#[derive(Debug, PartialEq)]
pub(super) enum Change {
    Enabled(bool),
    At(Time),
}

/// A number in digits or in words: "сто двадцать пять".
fn number(words: &[&str]) -> Option<u64> {
    const NUMBERS: &[(&str, u64)] = &[
        ("один", 1),
        ("одну", 1),
        ("одна", 1),
        ("два", 2),
        ("две", 2),
        ("три", 3),
        ("четыре", 4),
        ("пять", 5),
        ("шесть", 6),
        ("семь", 7),
        ("восемь", 8),
        ("девять", 9),
        ("десять", 10),
        ("одиннадцать", 11),
        ("двенадцать", 12),
        ("тринадцать", 13),
        ("четырнадцать", 14),
        ("пятнадцать", 15),
        ("шестнадцать", 16),
        ("семнадцать", 17),
        ("восемнадцать", 18),
        ("девятнадцать", 19),
        ("двадцать", 20),
        ("тридцать", 30),
        ("сорок", 40),
        ("пятьдесят", 50),
        ("шестьдесят", 60),
        ("семьдесят", 70),
        ("восемьдесят", 80),
        ("девяносто", 90),
        ("сто", 100),
        ("двести", 200),
        ("триста", 300),
        ("четыреста", 400),
        ("пятьсот", 500),
        ("шестьсот", 600),
        ("семьсот", 700),
        ("восемьсот", 800),
        ("девятьсот", 900),
    ];
    if let [digits] = words {
        if digits.bytes().all(|b| b.is_ascii_digit()) {
            return digits.parse().ok();
        }
    }
    // Hundreds, then tens, then units. The teens leave no room for units.
    let mut total = 0;
    let mut room = 1000;
    for word in words {
        let (_, n) = NUMBERS.iter().find(|(w, _)| w == word)?;
        if *n >= room {
            return None;
        }
        total += n;
        room = match n {
            100.. => 100,
            20.. => 10,
            _ => 0,
        };
    }
    (total > 0).then_some(total)
}

/// Hours, then minutes, then seconds. Nothing else.
fn duration(mut words: &[&str]) -> Option<u64> {
    let mut total = 0u64;
    let mut previous = 86400;
    while !words.is_empty() {
        let unit = words.iter().enumerate().find_map(|(i, w)| {
            Some((
                i,
                match *w {
                    "час" | "часа" | "часов" | "ч" => 3600,
                    "минуту" | "минуты" | "минут" | "мин" => 60,
                    "секунду" | "секунды" | "секунд" | "сек" => 1,
                    _ => return None,
                },
            ))
        });
        let Some((i, factor)) = unit else {
            // "Час двадцать" leaves out the word for minutes.
            let minutes = number(words).filter(|n| previous == 3600 && *n < 60)?;
            total += minutes * 60;
            break;
        };
        let amount = match &words[..=i] {
            ["час" | "минуту" | "секунду"] => 1,
            _ => number(&words[..i])?,
        };
        if factor >= previous || amount == 0 {
            return None;
        }
        previous = factor;
        total = total.checked_add(amount.checked_mul(factor)?)?;
        words = &words[i + 1..];
    }
    (1..=86400).contains(&total).then_some(total)
}

/// The one duration mentioned anywhere in a phrase. None when there is no
/// duration, or more than one.
pub(super) fn spoken_duration(words: &[&str]) -> Option<u64> {
    let amount = |words: &[&str]| match words {
        ["полминуты"] => Some(30),
        ["полчаса"] => Some(1800),
        ["полтора" | "полутора", "часа" | "часов"] => Some(5400),
        ["полторы" | "полутора", "минуты" | "минут"] => Some(90),
        [n @ .., "с", "половиной", unit] => {
            let unit = match *unit {
                "часа" | "часов" => 3600,
                "минуты" | "минут" => 60,
                _ => return None,
            };
            Some(number(n)? * unit + unit / 2)
        }
        _ => duration(words),
    };
    let mut found = None;
    let mut start = 0;
    while start < words.len() {
        let longest = (start + 1..=words.len().min(start + 8))
            .rev()
            .find_map(|end| Some((end, amount(&words[start..end])?)));
        let Some((end, seconds)) = longest else {
            start += 1;
            continue;
        };
        // "Час с четвертью", "час и пятнадцать": this is not all of it.
        let number_at = |i: usize| words.get(i).is_some_and(|w| number(&[w]).is_some());
        let more = match words.get(end) {
            Some(&"с") => true,
            Some(&"и") => number_at(end + 1),
            _ => number_at(end),
        };
        if more || start > 0 && number_at(start - 1) {
            return None;
        }
        if found
            .replace(seconds)
            .is_some_and(|before| before != seconds)
        {
            return None;
        }
        start = end;
    }
    found.filter(|n| (1..=86400).contains(n))
}

#[cfg(test)]
mod tests {
    use super::spoken_duration;

    #[test]
    fn a_duration_is_taken_whole_or_not_at_all() {
        for (text, seconds) in [
            ("засеки сто двадцать минут и выключи подсветку", Some(7200)),
            ("таймер на сто пятьдесят секунд", Some(150)),
            ("двести сорок пять секунд", Some(245)),
            ("90 минут", Some(5400)),
            ("час двадцать минут тридцать секунд", Some(4830)),
            ("на час", Some(3600)),
            ("двадцать пять минут", Some(1500)),
            ("полтора часа", Some(5400)),
            ("две с половиной минуты", Some(150)),
            ("полчаса", Some(1800)),
            // Two durations, too long, or none.
            ("пять минут или десять минут", None),
            ("тридцать часов", None),
            ("засеки час двадцать", Some(4800)),
            ("на два часа 15", Some(8100)),
            ("сто двадцать", None),
            ("поставь таймер на два часа с половиной", None),
            ("на час с четвертью", None),
            ("на час и пятнадцать", None),
            ("разбуди в семь", None),
        ] {
            let words: Vec<_> = text.split(' ').collect();
            assert_eq!(spoken_duration(&words), seconds, "{text}");
        }
    }
}
