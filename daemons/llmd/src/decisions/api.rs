//! The model only selects labels. All tool names, targets and arguments are local.
use super::{
    natural::Earlier,
    open,
    service::{self, Service},
    Ask, Target,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Intent {
    Play,
    Resume,
    Pause,
    Stop,
    Next,
    Previous,
    StripOn,
    StripOff,
    LightsOn,
    LightsOff,
    Volume,
    VolumeSet,
    Louder,
    Quieter,
    TimerStart,
    TimerCancel,
    TimerRemaining,
    AlarmNext,
    AlarmRemaining,
    AlarmEnable,
    AlarmDisable,
    AlarmMove,
    AlarmSet,
    AlarmDelete,
    DndOn,
    DndOff,
    Now,
    Queue,
    Services,
    Timers,
    Alarms,
    LocalTime,
    Date,
    StripState,
    RingState,
    DndState,
    LightState,
    LitRooms,
    Indoor,
    Weather,
    DeviceState,
    AdjustLights,
    AdjustStrip,
    CycleStrip,
    RingOn,
    RingOff,
    DeviceOn,
    DeviceOff,
    DeviceSet,
    Like,
    Unlike,
    ShuffleOn,
    ShuffleOff,
    Repeat,
    RepeatOff,
    Restart,
    Forward,
    Back,
    NamedPlay,
    Enqueue,
    Search,
    AllOff,
}

#[derive(Deserialize)]
pub(super) struct Answer {
    #[serde(rename = "type")]
    pub(super) kind: String,
    pub(super) name: String,
    /// Missing in a refusal to answer this one question.
    pub(super) choice: Option<String>,
}

#[derive(Debug, PartialEq)]
pub(super) enum Selection {
    Forecast {
        request: super::forecast::Request,
        /// No day was named, so it is the day of the previous forecast.
        same_period: bool,
    },
    Commands(Vec<(Target, Intent)>),
    /// The position of the name that the user meant.
    Named(Option<usize>),
}

fn transport(e: ureq::Error) -> &'static str {
    match e {
        ureq::Error::Timeout(_) => "network_timeout",
        ureq::Error::Io(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) =>
        {
            "network_timeout"
        }
        _ => "network_error",
    }
}

/// The service usually answers within half a second, but a single request can
/// hang for seconds while an identical one is answered at once. Do not wait
/// for the timeout: ask again and take the first answer. The lookup has no
/// side effects, so a late duplicate is simply dropped.
fn hedge<T: Send + 'static>(
    limit: Duration,
    usual: Duration,
    post: impl Fn(Duration) -> Result<T, &'static str> + Send + Sync + 'static,
) -> Result<T, &'static str> {
    use std::sync::mpsc::{channel, RecvTimeoutError};
    let start = Instant::now();
    let left = || limit.saturating_sub(start.elapsed());
    let post = std::sync::Arc::new(post);
    let (tx, rx) = channel();
    let (mut sent, mut failed) = (0, 0);
    let mut send = true;
    loop {
        if send {
            sent += 1;
            let (post, tx, budget) = (post.clone(), tx.clone(), left());
            std::thread::spawn(move || {
                let _ = tx.send((sent, post(budget)));
            });
        }
        let more = sent < super::ATTEMPTS;
        let wait = if more { left().min(usual) } else { left() };
        let reason = match rx.recv_timeout(wait) {
            Ok((winner, Ok(answer))) => {
                if sent > 1 {
                    log::info!(
                        "decisions: hedge sent={sent} winner={winner} elapsed_ms={}",
                        start.elapsed().as_millis()
                    );
                }
                return Ok(answer);
            }
            Ok((_, Err(reason))) => {
                failed += 1;
                // A rejected or unreadable answer is final, unless a
                // duplicate is still on its way.
                if !reason.starts_with("network_") || !more {
                    if failed == sent {
                        return Err(reason);
                    }
                    send = false;
                    continue;
                }
                reason
            }
            Err(RecvTimeoutError::Timeout) => "slow",
            Err(RecvTimeoutError::Disconnected) => return Err("network_error"),
        };
        if left().is_zero() {
            return Err("network_timeout");
        }
        send = more;
        if send {
            log::info!(
                "decisions: hedge reason={reason} elapsed_ms={}",
                start.elapsed().as_millis()
            );
        }
    }
}

pub(super) struct Client {
    agent: ureq::Agent,
    key: String,
    service: &'static dyn Service,
    #[cfg(test)]
    endpoint: String,
}

impl Client {
    pub(super) fn new(
        agent: ureq::Agent,
        service: service::Name,
        key: String,
    ) -> Result<Self, &'static str> {
        let key = key.trim();
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("invalid API key file");
        }
        let service = service.service();
        Ok(Self {
            agent,
            key: key.to_owned(),
            service,
            #[cfg(test)]
            endpoint: service.endpoint().to_owned(),
        })
    }

    pub(super) fn classify(&self, text: &str, ask: &Ask) -> Result<Selection, &'static str> {
        let open = match ask {
            Ask::Named(what, names) => {
                let body = super::music::question(text, what, names);
                let asked = body["questions"].as_array().ok_or("invalid_answer")?;
                let answers =
                    open::Answers::read(asked, self.send(&body, super::CLASSIFY)?.answers)?;
                return Ok(Selection::Named(answers.get("name").parse().ok()));
            }
            Ask::Open(open) => open,
        };
        let earlier = open.earlier.as_ref();
        let context = format!(
            "{}{}",
            open.ringing.map(open::ringing).unwrap_or_default(),
            earlier.map(Earlier::preface).unwrap_or_default()
        );
        let start = Instant::now();
        let send = |body: &Value| {
            let mut body = body.clone();
            let input = body["input"].as_str().unwrap_or_default();
            body["input"] = json!(format!("{context}{input}"));
            // All the calls for one request share its time.
            self.send(&body, super::BUDGET.saturating_sub(start.elapsed()))
        };
        let mut plan = super::natural::Plan::new(text, open.period);
        if earlier.is_some_and(Earlier::question) {
            plan.ask(open::title_question());
        }
        open::choose(&plan, text, open, send, super::device::discover)
    }

    fn send(&self, body: &Value, left: Duration) -> Result<super::natural::Decision, &'static str> {
        #[cfg(test)]
        let endpoint = self.endpoint.clone();
        #[cfg(not(test))]
        let endpoint = self.service.endpoint();
        let asked = body["questions"].as_array().ok_or("invalid_answer")?;
        let (agent, service) = (self.agent.clone(), self.service);
        let usual = service.usual();
        let (body, (header, key)) = (service.request(body), service.auth(&self.key));
        // The entire response, including the body, must arrive on time.
        let bytes = hedge(left.min(super::CLASSIFY), usual, move |budget| {
            let start = Instant::now();
            let mut response = agent
                .post(&*endpoint)
                .config()
                .timeout_global(Some(budget))
                .max_redirects(0)
                .build()
                .header(header, &key)
                .send_json(&body)
                .map_err(transport)?;
            // Tells a slow service from a slow network.
            let waited = start.elapsed();
            if waited > usual {
                let server = service.took(response.headers());
                log::info!(
                    "decisions: slow_answer ms={} server_ms={server:?}",
                    waited.as_millis()
                );
            }
            if !response.status().is_success() {
                log::warn!("decisions: HTTP {}", response.status().as_u16());
                return Err("api_rejected");
            }
            response
                .body_mut()
                .with_config()
                .limit(256 * 1024)
                .read_to_vec()
                .map_err(|err| match err {
                    ureq::Error::Timeout(_) | ureq::Error::Io(_) => transport(err),
                    _ => "invalid_answer",
                })
        })?;
        self.service.decision(asked, &bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stalled_classifier_is_overtaken_by_a_duplicate() {
        use std::{
            io::{BufRead, BufReader, Read, Write},
            net::TcpListener,
        };

        let text = "Which one?";
        let ask = Ask::Named("lamp", vec!["Bed".into(), "Desk".into()]);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let agent = ureq::Agent::config_builder().proxy(None).build().into();
        let mut client = Client::new(agent, service::Name::OpenAi, "mock".into()).unwrap();
        client.endpoint = format!("http://{}/decisions", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            // Return headers but hold the body of the first response open.
            let mut stalled = None;
            let answer =
                br#"{"answers":[{"type":"choice","name":"name","choice":"1","confidence":0.99}]}"#;
            for attempt in 0..2 {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut reader = BufReader::new(&socket);
                let headers = reader
                    .by_ref()
                    .lines()
                    .map(Result::unwrap)
                    .take_while(|line| !line.is_empty())
                    .collect::<Vec<_>>();
                assert!(headers[0].starts_with("POST /decisions "));
                let length = headers
                    .iter()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap();
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let body: Value = serde_json::from_slice(&body).unwrap();
                assert!(body["input"].as_str().unwrap().ends_with(text));
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    answer.len()
                )
                .unwrap();
                if attempt == 0 {
                    stalled = Some(socket);
                } else {
                    socket.write_all(answer).unwrap();
                }
            }
            drop(stalled);
        });
        let usual = client.service.usual();
        let start = Instant::now();
        let result = client.classify(text, &ask).unwrap();
        let elapsed = start.elapsed();
        assert_eq!(result, Selection::Named(Some(1)));
        assert!(elapsed >= usual && elapsed < usual * 2, "{elapsed:?}");
        server.join().unwrap();
    }
}

#[test]
fn duplicates_overlap_and_only_transport_failures_ask_again() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering::SeqCst},
        Arc,
    };
    const USUAL: Duration = Duration::from_millis(500);
    // Each step is the delay and the outcome of that attempt.
    type Step = (u64, Result<u8, &'static str>);
    let run = |steps: &'static [Step]| {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let start = Instant::now();
        let result = hedge(super::CLASSIFY, USUAL, move |budget| {
            assert!(budget <= super::CLASSIFY);
            let (delay, result) = steps[count.fetch_add(1, SeqCst)];
            std::thread::sleep(Duration::from_millis(delay).min(budget));
            result
        });
        (result, calls.load(SeqCst), start.elapsed())
    };
    assert_eq!(run(&[(0, Ok(1))]).1, 1);
    for reason in ["network_error", "network_timeout"] {
        let (result, calls, took) = run([[(0, Err(reason)), (0, Ok(2))]].concat().leak());
        assert_eq!((result, calls), (Ok(2), 2));
        assert!(took < USUAL);
    }
    for reason in ["invalid_answer", "api_rejected", "other"] {
        let (result, calls, _) = run([[(0, Err(reason)), (0, Ok(2))]].concat().leak());
        assert_eq!((result, calls), (Err(reason), 1));
    }
    // The original can still win, and a rejected duplicate cannot cancel it.
    assert_eq!(run(&[(700, Ok(1)), (3000, Ok(2))]).0, Ok(1));
    let (result, calls, _) = run(&[(700, Ok(1)), (0, Err("api_rejected"))]);
    assert_eq!((result, calls), (Ok(1), 2));
    // Two stalls in a row, then everything stalls until the deadline.
    let (result, calls, took) = run(&[(3000, Ok(1)), (3000, Ok(2)), (0, Ok(3))]);
    assert_eq!((result, calls), (Ok(3), 3));
    assert!(took < USUAL * 3);
    let stuck = (4000, Err("network_timeout"));
    let (result, calls, took) = run([stuck; 3].to_vec().leak());
    assert_eq!((result, calls), (Err("network_timeout"), 3));
    assert!(took < super::BUDGET, "{took:?}");
}
