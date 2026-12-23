//! GPT-Live on a ChatGPT (Codex) subscription. Not a documented public API; the wire contract
//! follows the working Go client gptlive-go:
//!
//! ```text
//! WebRTC (Opus audio + "oai-events" data channel) <-> chatgpt.com/backend-api/codex/realtime/calls
//! control WebSocket ("sideband")                  <-> wss://api.openai.com/v1/live/<call id>
//! ```
//!
//! WebRTC is str0m (sans-IO) driven by one media thread that owns the UDP socket. With a SOCKS5
//! `proxy` the media goes through it as well (UDP ASSOCIATE): OpenAI sees one client address,
//! not the station's own; without UDP support at the proxy the call falls back to direct UDP.
//! The server
//! is ICE-lite and drops a call after 30 s without STUN consent checks; str0m's full ICE agent
//! keeps sending binding requests on the selected pair (at least every `max_rto`), also during
//! continuous audio. Audio: Opus 48 kHz both ways (PCMU 8 kHz offered as a fallback). The
//! control channel carries turns, transcripts and "delegations" (requests the voice hands to us).

use crate::auth::{Creds, TokenSource};
use crate::g711;
use crate::net;
use crate::session::{Channel, LiveSession, SessionEvent, SessionFactory};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};
use str0m::format::Codec;
use str0m::media::{Direction, Frequency, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};

const CALL_URL: &str =
    "https://chatgpt.com/backend-api/codex/realtime/calls?intent=quicksilver&architecture=avas";
const SIDEBAND_URL: &str = "wss://api.openai.com/v1/live/";
/// Requested voice model. The ChatGPT route may omit the effective model id.
pub const DEFAULT_MODEL: &str = "gpt-live-1.2";
/// Bytes of text per context message.
const APPEND_MAX: usize = 500;
const FRAME: Duration = Duration::from_millis(20);
/// Output (decoded answer) rate; Opus RTP time is always 48 kHz.
const RATE: u32 = 48_000;
/// RTP timestamp step per 20 ms Opus frame.
const OPUS_STEP: u64 = 960;
/// Call setup limit; the microphone is buffered for all of it (the pre-roll plus what the user
/// said right after the wake word), so nothing said meanwhile is lost.
const SETUP_LIMIT: Duration = Duration::from_secs(20);
/// Backlog (in 20 ms frames) above which frames go out at double speed until the stream is live.
const CATCH_UP_FRAMES: usize = 5;
/// Lost incoming packets concealed (Opus PLC) at most per gap; longer gaps are just skipped.
const MAX_PLC_FRAMES: u64 = 10;
/// The microphone delivered nothing for this long: keep the stream alive with silence.
const MIC_STALL: Duration = Duration::from_millis(200);

#[derive(Clone)]
pub struct LiveConfig {
    pub model: String,
    pub voice: String,
    pub instructions: String,
    pub proxy: Option<String>,
    /// Microphone sample rate (16 or 48 kHz); Opus encodes it as is.
    pub mic_rate: u32,
}

pub struct GptLiveFactory {
    pub cfg: LiveConfig,
    pub tokens: Arc<TokenSource>,
    pub agent: ureq::Agent,
}

impl SessionFactory for GptLiveFactory {
    fn configure(&mut self, voice: &str, instructions: String) {
        self.cfg.voice = voice.to_owned();
        self.cfg.instructions = instructions;
    }

    fn open(&mut self, brief: &str) -> Result<Box<dyn LiveSession>, String> {
        let brief = brief.to_string();
        let (ev_tx, ev_rx) = mpsc::channel();
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let (cfg, tokens, agent, s) = (
            self.cfg.clone(),
            self.tokens.clone(),
            self.agent.clone(),
            stop.clone(),
        );
        std::thread::Builder::new()
            .name("gptlive".into())
            .spawn(move || {
                let tx = ev_tx.clone();
                if let Err(e) = run(cfg, &brief, tokens, agent, ev_tx, cmd_rx, s) {
                    log::error!("gpt-live: {e}");
                    let _ = tx.send(SessionEvent::Closed(e));
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Box::new(GptLiveSession {
            cmd: cmd_tx,
            events: ev_rx,
            stop,
        }))
    }
}

enum Cmd {
    Audio(Vec<i16>),
    Append(Value),
    Close,
}

pub struct GptLiveSession {
    cmd: Sender<Cmd>,
    events: Receiver<SessionEvent>,
    stop: Arc<AtomicBool>,
}

impl LiveSession for GptLiveSession {
    fn send_audio(&mut self, pcm: &[i16]) {
        let _ = self.cmd.send(Cmd::Audio(pcm.to_vec()));
    }
    fn poll(&mut self) -> Vec<SessionEvent> {
        self.events.try_iter().collect()
    }
    fn output_rate(&self) -> u32 {
        RATE
    }
    fn append(&mut self, text: &str, channel: Channel, delegation: Option<&str>) {
        for m in append_messages(text, channel, delegation) {
            let _ = self.cmd.send(Cmd::Append(m));
        }
    }
    fn close(&mut self) {
        let _ = self.cmd.send(Cmd::Close);
        self.stop.store(true, Ordering::SeqCst);
    }
}

impl Drop for GptLiveSession {
    fn drop(&mut self) {
        self.close();
    }
}

/// `session.context.append` (or `delegation.context.append`) messages, ≤ 500 bytes of text each.
pub fn append_messages(text: &str, channel: Channel, delegation: Option<&str>) -> Vec<Value> {
    let ch = match channel {
        Channel::Speak => "speakable",
        Channel::Silent => "commentary",
    };
    chunk(text, APPEND_MAX)
        .into_iter()
        .map(|part| {
            let mut m = json!({
                "type": "session.context.append",
                "channel": ch,
                "content": [{ "type": "input_text", "text": part }],
            });
            if let Some(id) = delegation {
                m["type"] = json!("delegation.context.append");
                m["delegation_item_id"] = json!(id);
            }
            m
        })
        .collect()
}

/// Splits text into pieces of at most `max` bytes without breaking a character.
pub fn chunk(text: &str, max: usize) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    for (i, c) in text.char_indices() {
        if i + c.len_utf8() - start > max && i > start {
            parts.push(&text[start..i]);
            start = i;
        }
    }
    parts.push(&text[start..]);
    parts
}

fn headers(c: &Creds) -> Vec<(&'static str, String)> {
    vec![
        ("Authorization", format!("Bearer {}", c.token)),
        ("ChatGPT-Account-ID", c.account.clone()),
        ("OpenAI-Alpha", "quicksilver=v2".into()),
        ("session-id", net::uuid()),
        ("thread-id", net::uuid()),
        ("x-session-id", net::uuid()),
        ("originator", "opencode".into()),
        ("User-Agent", "opencode-gpt-live/0.1.0".into()),
    ]
}

fn call_id(s: &str) -> bool {
    let s = s.trim();
    (s.starts_with("rtc_")
        && s.len() > 4
        && s[4..]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        || (s.len() == 36
            && s.chars().enumerate().all(|(i, c)| {
                if [8, 13, 18, 23].contains(&i) {
                    c == '-'
                } else {
                    c.is_ascii_hexdigit()
                }
            }))
}

enum CallError {
    Unauthorized,
    Other(String),
}

/// Trades the SDP offer for an answer and a call id.
fn create_call(
    agent: &ureq::Agent,
    hdrs: &[(&str, String)],
    sdp: &str,
    session: &Value,
) -> Result<(String, String), CallError> {
    let mut req = agent
        .post(CALL_URL)
        .header("Content-Type", "application/json");
    for (k, v) in hdrs {
        req = req.header(*k, v);
    }
    let mut r = req
        .send_json(json!({ "sdp": sdp, "session": session }))
        .map_err(|e| CallError::Other(format!("call setup: {e}")))?;
    let status = r.status().as_u16();
    let body = r
        .body_mut()
        .with_config()
        .limit(1 << 20)
        .read_to_string()
        .unwrap_or_default();
    match status {
        200..=299 => {}
        401 => return Err(CallError::Unauthorized),
        403 if body.contains("unsupported_country_region_territory") => {
            return Err(CallError::Other("call refused (403): OpenAI does not serve the region of this address (set `proxy`)".into()))
        }
        403 => return Err(CallError::Other("call refused (403): the plan may not include voice, or the voice allowance is used up".into())),
        429 => return Err(CallError::Other("voice limit reached (429), try again later".into())),
        s => return Err(CallError::Other(format!("call setup failed (HTTP {s})"))),
    }
    let header = |n: &str| {
        r.headers()
            .get(n)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string()
    };
    let id = header("location")
        .split('/')
        .rfind(|s| call_id(s))
        .map(str::to_string)
        .or_else(|| Some(header("openai-session-id")).filter(|s| call_id(s)));
    let id = id.ok_or_else(|| CallError::Other("no call id in the answer".into()))?;
    if body.trim().is_empty() {
        return Err(CallError::Other("empty SDP answer".into()));
    }
    Ok((id.trim().to_string(), body))
}

/// UDP socket on the address this host uses towards the internet (the host ICE candidate).
fn direct_socket() -> Result<UdpSocket, String> {
    UdpSocket::bind(SocketAddr::new(local_ipv4()?, 0)).map_err(|e| format!("udp: {e}"))
}

/// The address this host uses towards the internet (for the host ICE candidate).
fn local_ipv4() -> Result<IpAddr, String> {
    let s = UdpSocket::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
    s.connect("1.1.1.1:53")
        .map_err(|e| format!("no IPv4 route: {e}"))?;
    Ok(s.local_addr().map_err(|e| e.to_string())?.ip())
}

/// Which codec the call ended up with.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Audio {
    Opus,
    Pcmu,
}

fn run(
    cfg: LiveConfig,
    brief: &str,
    tokens: Arc<TokenSource>,
    agent: ureq::Agent,
    events: Sender<SessionEvent>,
    cmds: Receiver<Cmd>,
    stop: Arc<AtomicBool>,
) -> Result<(), String> {
    let t0 = Instant::now();
    let mut rtc = Rtc::builder()
        .clear_codecs()
        .enable_opus(true, false)
        .enable_pcmu(true, false)
        .build(t0);
    let (socket, relay) = match cfg.proxy.as_deref().filter(|p| !p.is_empty()) {
        Some(p) => match net::udp_relay(p) {
            Ok((s, r)) => {
                log::info!("gpt-live: media through the proxy (UDP relay)");
                (s, Some(r))
            }
            Err(e) => {
                log::warn!("gpt-live: media direct, the proxy gives no UDP relay: {e}");
                (direct_socket()?, None)
            }
        },
        None => (direct_socket()?, None),
    };
    let local = socket.local_addr().map_err(|e| e.to_string())?;
    rtc.add_local_candidate(Candidate::host(local, "udp").map_err(|e| e.to_string())?);
    let mut api = rtc.sdp_api();
    let mid = api.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None);
    api.add_channel("oai-events".into());
    let (offer, pending) = api.apply().ok_or("no SDP offer")?;

    let mut session = json!({
        "model": cfg.model,
        "instructions": cfg.instructions,
        "audio": { "output": { "voice": cfg.voice } },
        "delegation": { "type": "client" },
    });
    if !brief.is_empty() {
        // Developer messages are part of the conversation from its first moment: trusted facts
        // and rules (the session instructions alone are followed poorly).
        session["initial_items"] = json!([{ "type": "message", "role": "developer", "content": [{ "type": "input_text", "text": brief }] }]);
    }
    let sdp = offer.to_sdp_string();
    let mut creds = tokens.creds(false)?;
    let mut hdrs = headers(&creds);
    let (id, answer) = match create_call(&agent, &hdrs, &sdp, &session) {
        Ok(v) => v,
        Err(CallError::Unauthorized) => {
            creds = tokens.creds(true)?;
            hdrs = headers(&creds);
            create_call(&agent, &hdrs, &sdp, &session).map_err(|e| match e {
                CallError::Unauthorized => "GPT-Live rejected the sign-in (401)".to_string(),
                CallError::Other(s) => s,
            })?
        }
        Err(CallError::Other(e)) => return Err(e),
    };
    log::info!(
        "gpt-live: call {id} (plan {}, requested {})",
        creds.plan,
        cfg.model
    );
    let answer = str0m::change::SdpAnswer::from_sdp_string(&answer)
        .map_err(|e| format!("SDP answer: {e}"))?;
    rtc.sdp_api()
        .accept_answer(pending, answer)
        .map_err(|e| format!("SDP answer: {e}"))?;

    // Control channel on its own thread: reads events, writes queued messages.
    let (side_tx, side_rx) = mpsc::channel::<Value>();
    let started = Arc::new(AtomicBool::new(false));
    {
        let (proxy, events, stop, started) = (
            cfg.proxy.clone(),
            events.clone(),
            stop.clone(),
            started.clone(),
        );
        let hdrs: Vec<(&str, String)> = hdrs.iter().map(|(k, v)| (*k, v.clone())).collect();
        let url = format!("{SIDEBAND_URL}{id}");
        std::thread::Builder::new()
            .name("gptlive-ws".into())
            .spawn(move || {
                if let Err(e) = sideband(
                    &url,
                    &hdrs,
                    proxy.as_deref(),
                    side_rx,
                    &events,
                    &stop,
                    &started,
                ) {
                    if !stop.load(Ordering::SeqCst) {
                        let _ = events.send(SessionEvent::Closed(format!("control channel: {e}")));
                    }
                }
                stop.store(true, Ordering::SeqCst);
            })
            .map_err(|e| e.to_string())?;
    }

    media_loop(
        &mut rtc,
        &socket,
        relay.as_ref().map(|r| r.relay),
        local,
        mid,
        cfg.mic_rate,
        &events,
        &cmds,
        &side_tx,
        &stop,
        &started,
    )
}

#[allow(clippy::too_many_arguments)]
fn media_loop(
    rtc: &mut Rtc,
    socket: &UdpSocket,
    // SOCKS5 UDP relay: every datagram goes to it, wrapped, and comes back from it.
    relay: Option<SocketAddr>,
    local: SocketAddr,
    mid: Mid,
    mic_rate: u32,
    events: &Sender<SessionEvent>,
    cmds: &Receiver<Cmd>,
    side: &Sender<Value>,
    stop: &AtomicBool,
    started: &AtomicBool,
) -> Result<(), String> {
    let mic_frame = mic_rate as usize / 50; // 20 ms
    let max_backlog = mic_rate as usize * SETUP_LIMIT.as_secs() as usize;
    let mut enc = opus::Encoder::new(mic_rate, opus::Channels::Mono, opus::Application::Voip)
        .map_err(|e| e.to_string())?;
    enc.set_bitrate(opus::Bitrate::Bits(32_000)).ok();
    let mut dec = opus::Decoder::new(RATE, opus::Channels::Mono).map_err(|e| e.to_string())?;
    let mut down = g711::Down2::default();
    let mut down3 = crate::audio::Down3::default();
    let mut mic: VecDeque<i16> = VecDeque::new(); // at mic_rate
                                                  // RTP media time (48 kHz) the next incoming Opus packet should start at.
    let mut expected_in: Option<u64> = None;
    let mut mic_starved: Option<Instant> = None;
    let mut buf = vec![0u8; 2000];
    let mut next_frame = Instant::now();
    let mut sent_samples: u64 = 0;
    let mut codec: Option<(Audio, str0m::media::Pt)> = None;
    let mut connected = false;
    let setup_deadline = Instant::now() + SETUP_LIMIT;
    let mut ready_sent = false;
    let mut out_pcm: Vec<i16> = vec![0; 5760];
    let mut stats = Stats::new();
    loop {
        if stop.load(Ordering::SeqCst) {
            let _ = side.send(json!({ "type": "session.close" }));
            rtc.disconnect();
            return Ok(());
        }
        // Drain str0m.
        let timeout = loop {
            match rtc.poll_output().map_err(|e| e.to_string())? {
                Output::Timeout(t) => break t,
                Output::Transmit(t) => {
                    let _ = match relay {
                        Some(r) => socket.send_to(&net::udp_wrap(t.destination, &t.contents), r),
                        None => socket.send_to(&t.contents, t.destination),
                    };
                }
                Output::Event(e) => match e {
                    Event::Connected => {
                        connected = true;
                        log::info!("gpt-live: media connected");
                    }
                    Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                        let _ = events.send(SessionEvent::Closed("media connection lost".into()));
                        stop.store(true, Ordering::SeqCst);
                    }
                    Event::MediaData(d) => {
                        stats.received += 1;
                        let pcm: Vec<i16> = match d.params.spec().codec {
                            Codec::Opus => {
                                // Lost packets: conceal them (Opus PLC) so the answer keeps its
                                // timing instead of skipping ahead.
                                let t = d.time.rebase(Frequency::FORTY_EIGHT_KHZ).numer();
                                let mut pcm = Vec::new();
                                if let Some(e) = expected_in.filter(|e| t > *e) {
                                    let missing = (t - e) / OPUS_STEP;
                                    if missing > 0 {
                                        log::info!(
                                            "gpt-live: Opus gap {} ms, conceal={}",
                                            missing * FRAME.as_millis() as u64,
                                            missing <= MAX_PLC_FRAMES
                                        );
                                    }
                                    if missing <= MAX_PLC_FRAMES {
                                        for _ in 0..missing {
                                            if let Ok(n) = conceal_packet(&mut dec, &mut out_pcm) {
                                                pcm.extend_from_slice(&out_pcm[..n]);
                                            }
                                        }
                                    }
                                }
                                match dec.decode(&d.data, &mut out_pcm, false) {
                                    Ok(n) => {
                                        pcm.extend_from_slice(&out_pcm[..n]);
                                        expected_in = Some(t + n as u64);
                                        pcm
                                    }
                                    Err(e) => {
                                        log::debug!("opus decode: {e}");
                                        continue;
                                    }
                                }
                            }
                            Codec::PCMU => {
                                d.data.iter().flat_map(|&u| [g711::decode(u); 6]).collect()
                            }
                            _ => continue,
                        };
                        let _ = events.send(SessionEvent::Audio(pcm));
                    }
                    _ => {}
                },
            }
        };
        if codec.is_none() {
            if let Some(w) = rtc.writer(mid) {
                let pick = |c: Codec| {
                    w.payload_params()
                        .find(|p| p.spec().codec == c)
                        .map(|p| p.pt())
                };
                codec = pick(Codec::Opus)
                    .map(|pt| (Audio::Opus, pt))
                    .or_else(|| pick(Codec::PCMU).map(|pt| (Audio::Pcmu, pt)));
                if let Some((a, _)) = codec {
                    log::info!("gpt-live: audio {a:?}");
                }
            }
        }
        if !ready_sent && connected && started.load(Ordering::SeqCst) {
            ready_sent = true;
            let _ = events.send(SessionEvent::Ready);
        }
        if !ready_sent && Instant::now() > setup_deadline {
            return Err("timed out connecting to GPT-Live".into());
        }
        // Commands from llmd.
        while let Ok(c) = cmds.try_recv() {
            match c {
                Cmd::Audio(pcm) => {
                    mic.extend(pcm);
                    // Never drop what was said after the wake word: the backlog is sent (faster
                    // than real time, below) once the session runs. Only a stall past 5 s is cut.
                    if mic.len() > max_backlog {
                        log::warn!(
                            "gpt-live: microphone backlog over {} s, oldest audio dropped",
                            SETUP_LIMIT.as_secs()
                        );
                        while mic.len() > max_backlog {
                            mic.pop_front();
                        }
                    }
                }
                Cmd::Append(m) => {
                    let _ = side.send(m);
                }
                Cmd::Close => stop.store(true, Ordering::SeqCst),
            }
        }
        // Outgoing audio, one 20 ms frame at a time. Before the session runs: silence on the
        // clock. Once it runs the microphone sets the pace: a frame goes out as soon as one is
        // buffered (the mic arrives in uneven 40-60 ms bursts), never silence in its place —
        // that would punch holes into words. Only a real stall (no mic for 200 ms) is filled
        // with silence to keep the stream alive.
        let now = Instant::now();
        if now >= next_frame {
            if let (true, Some((audio, pt))) = (connected, codec) {
                let have = mic.len() >= mic_frame;
                let send = if !ready_sent || have {
                    true
                } else {
                    let since = *mic_starved.get_or_insert(now);
                    now.duration_since(since) >= MIC_STALL
                };
                if !send {
                    next_frame = now + Duration::from_millis(5); // look again shortly
                } else {
                    let mut frame = vec![0i16; mic_frame];
                    if ready_sent && have {
                        for s in frame.iter_mut() {
                            *s = mic.pop_front().unwrap();
                        }
                        mic_starved = None;
                        stats.mic(&frame);
                    }
                    stats.sent += 1;
                    stats.report();
                    // A connect backlog goes out at double speed until the stream is live.
                    let catching_up = ready_sent && mic.len() > mic_frame * CATCH_UP_FRAMES;
                    next_frame += if catching_up { FRAME / 2 } else { FRAME };
                    if next_frame + FRAME * 5 < now {
                        next_frame = now; // long pause: restart the clock instead of bursting
                    }
                    let (data, freq, step): (Vec<u8>, Frequency, u64) = match audio {
                        Audio::Opus => {
                            let mut o = vec![0u8; 400];
                            let n = enc.encode(&frame, &mut o).map_err(|e| e.to_string())?;
                            o.truncate(n);
                            (o, Frequency::FORTY_EIGHT_KHZ, OPUS_STEP)
                        }
                        Audio::Pcmu => {
                            let mut s8 = Vec::with_capacity(160);
                            if mic_rate == 48_000 {
                                let mut s16 = Vec::with_capacity(320);
                                down3.push(&frame, &mut s16);
                                down.push(&s16, &mut s8);
                            } else {
                                down.push(&frame, &mut s8);
                            }
                            (
                                s8.iter().map(|&s| g711::encode(s)).collect(),
                                Frequency::new(8000).unwrap(),
                                160,
                            )
                        }
                    };
                    if let Some(w) = rtc.writer(mid) {
                        w.write(pt, now, MediaTime::new(sent_samples, freq), data)
                            .map_err(|e| e.to_string())?;
                    }
                    sent_samples += step;
                    continue; // a mutation: drain before anything else
                }
            } else {
                next_frame = now + FRAME;
            }
        }
        // Wait for a packet until the earliest deadline.
        let wake = timeout.min(next_frame);
        let wait = wake
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1));
        socket.set_read_timeout(Some(wait)).ok();
        let input = match socket.recv_from(&mut buf) {
            Ok((n, from)) => {
                let (source, start) = match relay {
                    None => (from, 0),
                    Some(r) if from == r => match net::udp_unwrap(&buf[..n]) {
                        Some(v) => v,
                        None => continue,
                    },
                    Some(_) => continue,
                };
                match (&buf[start..n]).try_into() {
                    Ok(contents) => Input::Receive(
                        Instant::now(),
                        Receive {
                            proto: Protocol::Udp,
                            source,
                            destination: local,
                            contents,
                        },
                    ),
                    Err(_) => continue,
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                Input::Timeout(Instant::now())
            }
            Err(e) => return Err(format!("udp: {e}")),
        };
        rtc.handle_input(input).map_err(|e| e.to_string())?;
    }
}

// For a missing packet Opus treats the output capacity as the requested
// duration. The normal decode buffer holds 120 ms, one lost frame is 20 ms.
fn conceal_packet(dec: &mut opus::Decoder, out: &mut [i16]) -> Result<usize, opus::Error> {
    dec.decode(&[], &mut out[..OPUS_STEP as usize], false)
}

/// The control channel: events from GPT-Live → `SessionEvent`s; queued messages → server.
fn sideband(
    url: &str,
    hdrs: &[(&str, String)],
    proxy: Option<&str>,
    out: Receiver<Value>,
    events: &Sender<SessionEvent>,
    stop: &AtomicBool,
    started: &AtomicBool,
) -> Result<(), String> {
    let wanted = [
        "Authorization",
        "ChatGPT-Account-ID",
        "OpenAI-Alpha",
        "session-id",
        "thread-id",
        "x-session-id",
        "originator",
        "User-Agent",
    ];
    let h: Vec<(&str, String)> = hdrs
        .iter()
        .filter(|(k, _)| wanted.contains(k))
        .cloned()
        .collect();
    let mut ws = None;
    let mut last = String::new();
    for attempt in 0..5 {
        match net::websocket(url, &h, proxy) {
            Ok(w) => {
                ws = Some(w);
                break;
            }
            Err(e) => last = e,
        }
        std::thread::sleep(Duration::from_millis(200 << attempt));
    }
    let mut ws = ws.ok_or(last)?;
    net::ws_tcp(&ws)
        .set_read_timeout(Some(Duration::from_millis(50)))
        .ok();
    loop {
        while let Ok(m) = out.try_recv() {
            ws.send(tungstenite::Message::text(m.to_string()))
                .map_err(|e| e.to_string())?;
        }
        if stop.load(Ordering::SeqCst) {
            let _ = ws.send(tungstenite::Message::text(
                json!({ "type": "session.close" }).to_string(),
            ));
            let _ = ws.close(None);
            return Ok(());
        }
        match ws.read() {
            Ok(tungstenite::Message::Text(t)) => {
                for e in parse_event(t.as_bytes(), started) {
                    let _ = events.send(e);
                }
            }
            Ok(tungstenite::Message::Close(_)) => return Err("closed by the server".into()),
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// One control message → events. The channel also mirrors raw audio and many deltas; only the
/// few kinds used here are kept.
pub fn parse_event(payload: &[u8], started: &AtomicBool) -> Vec<SessionEvent> {
    let Ok(v) = serde_json::from_slice::<Value>(payload) else {
        return vec![];
    };
    let s = |p: &Value| p.as_str().unwrap_or("").trim().to_string();
    match v["type"].as_str().unwrap_or("") {
        "session.started" | "session.updated" => {
            if v["type"] == "session.started" {
                started.store(true, Ordering::SeqCst);
            }
            v["session"]["model"]
                .as_str()
                .filter(|model| {
                    !model.is_empty()
                        && model.len() <= 128
                        && model.bytes().all(|b| b.is_ascii_graphic())
                })
                .map(|model| SessionEvent::Model(model.to_owned()))
                .into_iter()
                .collect()
        }
        "session.closed" => vec![SessionEvent::Closed(format!(
            "closed by the service: {}",
            s(&v["reason"])
        ))],
        "error"
            if v["error"]["code"] == "content_filter" || v["error"]["type"] == "content_filter" =>
        {
            vec![SessionEvent::ContentFiltered]
        }
        "error" => {
            log::warn!(
                "gpt-live error: {}",
                String::from_utf8_lossy(&payload[..payload.len().min(400)])
            );
            vec![]
        }
        "turn.created" => match v["turn"]["role"].as_str() {
            Some("user") => vec![SessionEvent::UserSpeaking],
            Some("assistant") => vec![SessionEvent::AssistantSpeaking],
            _ => vec![],
        },
        "input_transcript.added" => {
            // Progress alone buys time for turn.done. Do not retain partial
            // words, feed them to a tool, or count mirrored turn.delta events.
            if v["item"]["text"]
                .as_str()
                .is_some_and(|t| !t.trim().is_empty())
            {
                vec![SessionEvent::InputProgress]
            } else {
                vec![]
            }
        }
        // This stream includes the first fragment (often before turn.created).
        // turn.delta mirrors the rest. Preserve whitespace across fragments.
        "output_transcript.added" => match (
            v["start_ms"].as_u64(),
            v["end_ms"].as_u64(),
            v["item"]["text"].as_str(),
        ) {
            (Some(start_ms), Some(end_ms), Some(text))
                if start_ms < end_ms && !text.is_empty() && text.len() <= 4096 =>
            {
                vec![SessionEvent::OutputText {
                    start_ms,
                    end_ms,
                    text: text.into(),
                }]
            }
            _ => vec![],
        },
        "turn.done" => match v["turn"]["role"].as_str() {
            Some("user") => vec![SessionEvent::UserTurn(s(&v["turn"]["transcript"]))],
            Some("assistant") => vec![SessionEvent::AssistantTurn(s(&v["turn"]["transcript"]))],
            _ => vec![],
        },
        "delegation.created" => {
            let id = s(&v["item"]["id"]);
            if id.is_empty() {
                return vec![];
            }
            let text: String = v["item"]["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|p| p["type"] == "input_text")
                .filter_map(|p| p["text"].as_str())
                .collect();
            if text
                .trim()
                .eq_ignore_ascii_case(crate::session::END_SESSION)
            {
                return vec![SessionEvent::EndSession];
            }
            vec![SessionEvent::Delegation {
                id,
                text: text.trim().to_string(),
            }]
        }
        other => {
            // Unhandled server events: each type once per run, to see what the service does.
            static SEEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
            let mut seen = SEEN.lock().unwrap();
            if !seen.iter().any(|t| t == other) && seen.len() < 64 {
                seen.push(other.to_string());
                log::info!("gpt-live: event {other} (first time)");
            }
            vec![]
        }
    }
}

/// What went to and came from GPT-Live, logged every 5 s of a call: levels only, no audio is
/// kept. Tells "the server hears nothing" (too quiet, silence) from "nothing gets through".
struct Stats {
    since: Instant,
    sent: u32,
    voiced: u32,
    sumsq: f64,
    samples: u64,
    peak: u16,
    received: u32,
}

impl Stats {
    fn new() -> Self {
        Stats {
            since: Instant::now(),
            sent: 0,
            voiced: 0,
            sumsq: 0.0,
            samples: 0,
            peak: 0,
            received: 0,
        }
    }

    fn mic(&mut self, frame: &[i16]) {
        self.voiced += 1;
        for &x in frame {
            self.sumsq += f64::from(x) * f64::from(x);
            self.peak = self.peak.max(x.unsigned_abs());
        }
        self.samples += frame.len() as u64;
    }

    fn report(&mut self) {
        if self.since.elapsed() < Duration::from_secs(5) {
            return;
        }
        let db = |v: f64| {
            if v > 0.0 {
                20.0 * (v / 32768.0).log10()
            } else {
                -120.0
            }
        };
        let rms = if self.samples > 0 {
            (self.sumsq / self.samples as f64).sqrt()
        } else {
            0.0
        };
        log::info!(
            "gpt-live: 5 s: sent {} frames ({} from the mic), mic {:.0} dBFS rms / {:.0} dBFS peak, received {} packets",
            self.sent, self.voiced, db(rms), db(f64::from(self.peak)), self.received
        );
        *self = Stats::new();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_lost_opus_packet_fills_only_one_frame() {
        let mut dec = opus::Decoder::new(RATE, opus::Channels::Mono).unwrap();
        let mut out = [0; 5760];
        for _ in 0..MAX_PLC_FRAMES {
            assert_eq!(
                conceal_packet(&mut dec, &mut out).unwrap(),
                OPUS_STEP as usize
            );
        }
    }

    #[test]
    fn timed_speech_preserves_spaces_and_ignores_mirrors_and_bad_ranges() {
        let started = AtomicBool::new(true);
        let parse = |v: Value| parse_event(v.to_string().as_bytes(), &started);
        let mut v = json!({"type":"output_transcript.added", "start_ms":1600, "end_ms":1800,
            "item":{"type":"output_transcript","text":" Об"}});
        assert_eq!(
            parse(v.clone()),
            [SessionEvent::OutputText {
                start_ms: 1600,
                end_ms: 1800,
                text: " Об".into()
            }]
        );
        v["type"] = json!("turn.delta");
        assert!(parse(v.clone()).is_empty());
        v["type"] = json!("output_transcript.added");
        for end in [Value::Null, json!(-10), json!(1600), json!(1400)] {
            v["end_ms"] = end;
            assert!(parse(v.clone()).is_empty());
        }
    }

    #[test]
    fn model_is_only_reported_when_confirmed_by_server() {
        let started = AtomicBool::new(false);
        assert!(parse_event(br#"{"type":"session.updated","session":{}}"#, &started).is_empty());
        assert!(!started.load(Ordering::SeqCst));
        assert_eq!(
            parse_event(
                br#"{"type":"session.started","session":{"model":"gpt-live-1.1-codex"}}"#,
                &started
            ),
            vec![SessionEvent::Model("gpt-live-1.1-codex".into())]
        );
        assert!(started.load(Ordering::SeqCst));
    }

    #[test]
    fn chunks_on_char_boundaries() {
        let t = "аб".repeat(300); // 1200 bytes
        let parts = chunk(&t, APPEND_MAX);
        assert!(parts.iter().all(|p| p.len() <= APPEND_MAX));
        assert_eq!(parts.concat(), t);
        assert_eq!(chunk("", 10), vec![""]);
    }

    #[test]
    fn append_message_shapes() {
        let m = append_messages("hi", Channel::Speak, Some("item_1"));
        assert_eq!(m[0]["type"], "delegation.context.append");
        assert_eq!(m[0]["delegation_item_id"], "item_1");
        assert_eq!(m[0]["channel"], "speakable");
        let m = append_messages("bg", Channel::Silent, None);
        assert_eq!(m[0]["type"], "session.context.append");
        assert_eq!(m[0]["content"][0]["text"], "bg");
    }

    #[test]
    fn only_a_dedicated_delegation_ends_the_session() {
        let st = AtomicBool::new(true);
        let parse = |v: Value| parse_event(v.to_string().as_bytes(), &st);
        let delegate = |text: &str| {
            parse(json!({
                "type": "delegation.created", "item": {"id": "d", "content": [
                    {"type": "input_text", "text": text}
                ]}
            }))
        };
        assert_eq!(delegate(" end_session "), [SessionEvent::EndSession]);
        assert!(matches!(
            delegate("explain end_session").as_slice(),
            [SessionEvent::Delegation { .. }]
        ));
        for role in ["user", "assistant"] {
            let event = parse(
                json!({"type": "turn.done", "turn": {"role": role, "transcript": "end_session"}}),
            );
            assert!(matches!(
                event.as_slice(),
                [SessionEvent::UserTurn(_) | SessionEvent::AssistantTurn(_)]
            ));
        }
    }

    #[test]
    fn moderation_is_an_explicit_stop_not_a_generic_socket_error() {
        let started = AtomicBool::new(true);
        for error in [
            json!({"code":"content_filter"}),
            json!({"type":"content_filter"}),
        ] {
            let payload = json!({"type":"error","error":error});
            assert_eq!(
                parse_event(payload.to_string().as_bytes(), &started),
                [SessionEvent::ContentFiltered]
            );
        }
        assert!(parse_event(br#"{"type":"error","error":{"code":"invalid_request_error","message":"content_filter"}}"#, &started).is_empty());
    }

    #[test]
    fn input_fragments_only_signal_progress() {
        let started = AtomicBool::new(true);
        let event = |kind: &str, text: &str| {
            let payload = json!({"type":kind, "item":{"type":"input_transcript","text":text}});
            parse_event(payload.to_string().as_bytes(), &started)
        };
        assert_eq!(
            event("input_transcript.added", "таймер"),
            [SessionEvent::InputProgress]
        );
        assert_eq!(
            event("input_transcript.added", "end_session"),
            [SessionEvent::InputProgress]
        );
        assert!(event("input_transcript.added", "   ").is_empty());
        assert!(event("turn.delta", "таймер").is_empty());
    }

    #[test]
    fn parses_control_events() {
        let st = AtomicBool::new(false);
        assert!(parse_event(br#"{"type":"session.started"}"#, &st).is_empty());
        assert!(st.load(Ordering::SeqCst));
        assert_eq!(
            parse_event(
                br#"{"type":"turn.done","turn":{"role":"user","transcript":" hi "}}"#,
                &st
            ),
            vec![SessionEvent::UserTurn("hi".into())]
        );
        assert_eq!(
            parse_event(br#"{"type":"delegation.created","item":{"id":"d1","content":[{"type":"input_text","text":"set a timer"}]}}"#, &st),
            vec![SessionEvent::Delegation { id: "d1".into(), text: "set a timer".into() }]
        );
        assert!(parse_event(br#"{"type":"output_audio.delta","delta":"..."}"#, &st).is_empty());
        assert!(
            call_id("rtc_abc-1")
                && call_id("123e4567-e89b-12d3-a456-426614174000")
                && !call_id("calls")
        );
    }
}
