//! Command line, service links and voice backend construction.
use crate::{
    audio, auth, external, gptlive, load_earcons, net,
    prompts::instructions,
    search,
    session::{LoopbackFactory, SessionFactory},
    thinker::{DeviceCall, Thinker},
    tools, wake, xsearch, Config, Daemon, Msg,
};
use ls_ipc::{services, socket_path, Link, Server};
use serde_json::Value;
use std::{
    path::PathBuf,
    sync::{mpsc, Arc},
    time::Duration,
};

pub(super) fn run() -> Result<(), String> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|s| s == "thinker") {
        return external::cli(&args[1..]);
    }
    let (command, options) = match args.as_slice() {
        [command, rest @ ..] if matches!(command.as_str(), "login" | "decisions-check") => {
            (command.as_str(), rest)
        }
        options => ("", options),
    };
    let config_path = match options {
        [] => None,
        [flag, path] if flag == "--config" => Some(PathBuf::from(path)),
        _ => {
            return Err(
                "usage: llmd [login|decisions-check] [--config FILE] | llmd thinker …".into(),
            )
        }
    };
    let cfg: Config = match config_path.as_ref() {
        Some(path) => {
            let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
            serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?
        }
        None => Config::default(),
    };
    ls_hal::playback::handle_signals();
    let agent = net::agent(cfg.proxy.as_deref(), Duration::from_secs(30))?;
    if command == "decisions-check" {
        return crate::decisions::check(&cfg, agent);
    }
    if command == "login" {
        return auth::device_login(&agent, &cfg.auth_path());
    }
    let (tx, rx) = mpsc::channel();
    let api = Server::bind(socket_path(services::LLMD), tx.clone(), Msg::Api)
        .map_err(|e| format!("bind: {e}"))?;
    // The microphone: 48 kHz straight from ALSA (full band for GPT-Live), 16 kHz from maind.
    let mic_rate: u32 = if cfg.voice_source.starts_with("alsa:") {
        48_000
    } else {
        16_000
    };
    let mut tap = audio::Tap {
        dual: cfg.dual_vqe && mic_rate == 16_000,
        ..Default::default()
    };
    let mut wake = wake::Monitor::default();
    if let Some(w) = cfg.wake_word.as_ref() {
        wake::start(w, &mut tap, mic_rate, tx.clone(), &mut wake);
    }
    let maind = Link::spawn(
        "maind",
        socket_path(services::MAIND),
        vec![
            "assistant.".into(),
            "mic.".into(),
            "volume.".into(),
            "dnd.".into(),
            "timer.".into(),
            "alarm.changed".into(),
            "geo.changed".into(),
        ],
        tx.clone(),
        Msg::Maind,
    );
    let mediad = Link::spawn(
        "mediad",
        socket_path(services::MEDIAD),
        vec![],
        tx.clone(),
        Msg::Mediad,
    );
    let (input, blocks) = audio::Input::new(tx.clone(), tap);
    match cfg.voice_source.strip_prefix("alsa:") {
        Some(dev) => audio::spawn_alsa_reader(dev.to_string(), mic_rate, cfg.mic_channel, input),
        None => audio::spawn_voice_reader(socket_path(services::VOICE), input),
    }

    let (voice, thinker) = sessions(&cfg, agent, mic_rate, &maind, &mediad)?;
    let mut d = Daemon::new(cfg, api, maind, mediad, tx, voice, mic_rate);
    d.config_path = config_path;
    d.wake = wake;
    d.thinker = thinker;
    if let Some(t) = &d.thinker {
        let cfg = &d.cfg.decisions;
        if cfg.key_file().is_some() {
            match crate::decisions::Router::new(t.agent.clone(), cfg, t.device.clone()) {
                Ok(router) => {
                    log::info!("decisions: service={:?}", cfg.service);
                    d.decisions = Some(router);
                }
                Err(e) => log::warn!("decisions disabled: {e}"),
            }
        }
        if let Err(e) = d.reload_thinker() {
            log::warn!("external thinker disabled: {e}");
        }
    }
    if let Err(e) = d.mcp.reload() {
        log::warn!("MCP disabled: {e}");
    }
    d.earcon = load_earcons(&d.cfg.earcon);
    log::info!(
        "llmd ready on {} (session {}, voice from {})",
        d.api.path().display(),
        d.cfg.session,
        d.cfg.voice_source
    );
    d.run(rx, blocks);
    Ok(())
}

/// Rear light commands need no event subscription. Reconnect for each request.
fn ambient_call(method: &str, params: Value) -> Result<Value, String> {
    let client = ls_ipc::Client::connect(socket_path(services::AMBILIGHTD), |_| {}, || {})
        .map_err(|e| format!("rear light unavailable: {e}"))?;
    client
        .call(method, params, Duration::from_secs(2))
        .map_err(|e| e.to_string())
}

fn device_calls(maind: Link, mediad: Link) -> DeviceCall {
    Arc::new(move |svc: &str, method: &str, p: Value| {
        let link = match svc {
            services::MAIND => &maind,
            services::MEDIAD => &mediad,
            services::AMBILIGHTD => return ambient_call(method, p),
            _ => return Err(format!("unknown service {svc}")),
        };
        // music.* and transport (seek/shuffle/repeat on an app's queue) wait for
        // the provider; mediad answers within 20 s.
        if method.starts_with("music.") || method == "media.command" {
            link.call_timeout(method, p, Duration::from_secs(25))
        } else {
            link.call(method, p)
        }
        .map_err(|e| match e.data {
            // The reason (not_found, auth_required, ...) is what the model needs.
            Some(d) => format!("{} ({})", e.message, d),
            None => e.to_string(),
        })
    })
}

type Sessions = (Box<dyn SessionFactory>, Option<Arc<Thinker>>);

fn sessions(
    cfg: &Config,
    agent: ureq::Agent,
    mic_rate: u32,
    maind: &Link,
    mediad: &Link,
) -> Result<Sessions, String> {
    match cfg.session.as_str() {
        "loopback" => return Ok((Box::new(LoopbackFactory { mic_rate }), None)),
        "gpt-live" => {}
        other => return Err(format!("unknown session backend {other}")),
    }
    let tokens = Arc::new(auth::TokenSource::new(
        cfg.auth_path(),
        agent.clone(),
        cfg.auth_refresh,
    ));
    if let Err(e) = tokens.creds(false) {
        log::error!("{e}");
    }
    let thinker = Thinker {
        agent: agent.clone(),
        tokens: tokens.clone(),
        search: Arc::new(search::Search::new(
            agent.clone(),
            tools::duration(cfg.search_timeout.as_deref(), "SEARCH_TIMEOUT", 20)?,
        )),
        x: Arc::new(xsearch::XSearch::configured(
            agent.clone(),
            xsearch::XKeys::resolve(cfg.twitterapi_key.clone(), cfg.getxapi_key.clone()),
            cfg,
        )?),
        research: tools::Tools::new(agent.clone(), cfg)?,
        device: device_calls(maind.clone(), mediad.clone()),
        model: cfg.think_model.clone(),
        effort: cfg.think_effort.clone(),
    };
    let voice = gptlive::GptLiveFactory {
        cfg: gptlive::LiveConfig {
            model: cfg.live_model.clone(),
            voice: cfg.voice.clone(),
            instructions: instructions(cfg),
            proxy: cfg.proxy.clone(),
            mic_rate,
        },
        tokens,
        agent,
    };
    Ok((Box::new(voice), Some(Arc::new(thinker))))
}
