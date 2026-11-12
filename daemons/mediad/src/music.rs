//! `music.*`: provider-neutral search / browse / play (docs/music-api.md). Pure logic: inputs are
//! requests, provider replies, player changes and the clock; outputs are [`Out`]s that the
//! daemon executes. Requests are answered asynchronously: each one becomes a `provider.request
//! {rid, ...}` event to the provider's adapter, whose `provider.reply {rid, ...}` completes it.

use ls_ipc::{RpcError, RpcResult};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

/// Extra time `wait: "playing"` may add to a `play`.
pub const WAIT_PLAYING: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq)]
pub enum Out {
    /// Event to one client (the provider's adapter).
    Send {
        client: u64,
        event: &'static str,
        data: Value,
    },
    /// Answer to a deferred request.
    Reply {
        client: u64,
        id: Option<u64>,
        result: RpcResult,
    },
    /// Broadcast event.
    Emit { event: &'static str, data: Value },
}

/// A registered provider (the `provider` block of `player.register`).
#[derive(Debug, Clone, PartialEq)]
pub struct Provider {
    pub name: String,
    /// Player id of the adapter that serves it.
    pub player: String,
    /// Adapter connection; 0 while it is away.
    pub client: u64,
    pub kinds: Vec<String>,
    pub features: BTreeSet<String>,
    /// `ok`, `outdated` (receiver without the music commands) or `down` (receiver away).
    pub status: String,
}

/// What is playing now, for `current*` refs and transport commands.
#[derive(Debug, Clone, Default)]
pub struct Current {
    /// Player id of the active player.
    pub player: Option<String>,
    /// Its current item (`Item` with `ref`), if known.
    pub item: Option<Value>,
}

#[derive(Debug, Clone, PartialEq)]
enum Stage {
    /// Pass the provider's result through (`search` gets `provider` added).
    Forward,
    /// `play`: answer, or with `wait` keep waiting for the sound.
    Play { wait: bool },
    /// `current:album|artist` whose ref was unknown: this is the `get` of the current track;
    /// then `job` goes out with `params.ref` set to its album / first artist.
    Resolve { rel: &'static str, job: Job },
    /// `music.cancel` of a request already at the provider: the provider decides
    /// (`{cancelled: bool}`); the target keeps waiting for its own answer meanwhile.
    Cancel,
}

/// How long the provider may take to decide a `music.cancel`.
const CANCEL_DECISION: Duration = Duration::from_secs(5);

/// A request ready for its provider (after the local `current*` resolution).
#[derive(Debug, Clone, PartialEq)]
struct Job {
    provider: String,
    method: String,
    params: Map<String, Value>,
    /// `current:album|artist` whose ref is not in the current item: `get` params.ref first.
    rel: Option<&'static str>,
    wait: bool,
}

#[derive(Debug, Clone)]
struct Pending {
    client: u64,
    id: Option<u64>,
    provider: String,
    method: String,
    stage: Stage,
    /// The client's absolute deadline: one per request, across all of its steps.
    deadline: Instant,
    /// play/enqueue order: they reach the provider in the order they were asked.
    seq: Option<u64>,
    /// [`Music::starts`] when it went to the provider: `wait: playing` needs a later start.
    baseline: u64,
}

/// An enqueue that waits for an older play/enqueue still being resolved.
#[derive(Debug, Clone)]
struct Held {
    client: u64,
    id: Option<u64>,
    job: Job,
    seq: u64,
    deadline: Instant,
}

#[derive(Debug, Clone)]
struct Waiter {
    client: u64,
    id: Option<u64>,
    result: Value,
    player: String,
    provider: String,
    deadline: Instant,
    /// The play it belongs to (a newer play supersedes it).
    seq: u64,
    now_ref: Option<String>,
    context_ref: Option<String>,
    /// [`Music::starts`] when the play went to the provider: only a later start counts.
    baseline: u64,
}

/// What a player did last, for `wait: playing`.
#[derive(Debug, Clone, Default)]
struct Seen {
    playing: bool,
    /// [`Music::starts`] of its last transition to playing, and its item/context then.
    start: u64,
    start_item: Option<String>,
    start_context: Option<String>,
}

pub struct Music {
    pub default_provider: String,
    providers: BTreeMap<String, Provider>,
    pending: BTreeMap<u64, Pending>,
    held: Vec<Held>,
    waiters: Vec<Waiter>,
    seen: BTreeMap<String, Seen>,
    next_rid: u64,
    next_seq: u64,
    /// Counter of transitions to playing, over all players.
    starts: u64,
}

/// Provider error as an RPC error (`code 3`, `data.reason`).
pub fn perr(reason: &str, message: impl Into<String>) -> RpcError {
    let retryable = matches!(
        reason,
        "rate_limited" | "network" | "timeout" | "provider_unavailable" | "busy"
    );
    // Parameters the provider rejected are the caller's mistake, like ours: -32602.
    let code = if reason == "bad_params" {
        RpcError::BAD_PARAMS
    } else {
        RpcError::PROVIDER
    };
    RpcError::new(code, message).with_data(json!({ "reason": reason, "retryable": retryable }))
}

/// A provider's `error` object (`{reason, message, retryable, retry_after_ms?}`) as an RPC error.
fn from_provider(e: &Value) -> RpcError {
    let reason = e["reason"].as_str().unwrap_or("provider_error");
    let mut err = perr(reason, e["message"].as_str().unwrap_or(reason));
    if let Some(d) = err.data.as_mut() {
        if let Some(r) = e["retryable"].as_bool() {
            d["retryable"] = json!(r);
        }
        if let Some(ms) = e["retry_after_ms"].as_u64() {
            d["retry_after_ms"] = json!(ms);
        }
    }
    err
}

/// Timeouts of section 6: (mediad → client, margin kept back from the adapter's deadline).
/// The adapter gets what is left of the client's deadline minus the margin, so every layer
/// gives up before the one above it.
fn timeouts(method: &str) -> (Duration, Duration) {
    match method {
        "play" | "enqueue" => (Duration::from_secs(20), Duration::from_secs(5)),
        _ => (Duration::from_secs(15), Duration::from_secs(3)),
    }
}

/// Feature a provider must announce for a method (`None`: always allowed).
fn feature(method: &str) -> Option<&'static str> {
    Some(match method {
        "search" => "search",
        "get" => "get",
        "list" => "list",
        "play" => "play",
        "enqueue" => "enqueue",
        "queue" => "queue",
        "like" => "like",
        "seek" | "restart" => "seek",
        _ => return None,
    })
}

pub const TRANSPORT: &[&str] = &["seek", "restart", "shuffle", "repeat"];

fn is_ordered(method: &str) -> bool {
    method == "play" || method == "enqueue"
}

impl Music {
    pub fn new(default_provider: &str) -> Self {
        Music {
            default_provider: default_provider.to_string(),
            providers: BTreeMap::new(),
            pending: BTreeMap::new(),
            held: Vec::new(),
            waiters: Vec::new(),
            seen: BTreeMap::new(),
            next_rid: 1,
            next_seq: 1,
            starts: 0,
        }
    }

    pub fn provider_of_player(&self, player: &str) -> Option<&Provider> {
        self.providers.values().find(|p| p.player == player)
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        let p = self.pending.values().map(|p| p.deadline);
        let h = self.held.iter().map(|h| h.deadline);
        let w = self.waiters.iter().map(|w| w.deadline);
        p.chain(h).chain(w).min()
    }

    /// `player.register` from `client`: `block` is its `provider` object, if any.
    pub fn register(&mut self, client: u64, player: &str, block: Option<&Value>) -> Vec<Out> {
        let mut out = Vec::new();
        // The adapter of this player was replaced: what it had in flight is lost.
        let old: Vec<u64> = self
            .providers
            .values()
            .filter(|p| p.player == player && p.client != client && p.client != 0)
            .map(|p| p.client)
            .collect();
        for c in old {
            out.extend(self.fail_provider_client(c));
        }
        match block.filter(|b| b.is_object()) {
            Some(b) => {
                let name = b["name"].as_str().unwrap_or(player).to_string();
                let strings = |v: &Value| -> Vec<String> {
                    v.as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                };
                let features: BTreeSet<String> = strings(&b["features"]).into_iter().collect();
                let status = b["status"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| if features.is_empty() { "down" } else { "ok" }.into());
                // A provider going down fails its requests now rather than at their deadline.
                if status != "ok" {
                    out.extend(self.fail_provider_client(client));
                }
                self.providers
                    .retain(|_, p| p.player != player || p.name == name);
                self.providers.insert(
                    name.clone(),
                    Provider {
                        name,
                        player: player.to_string(),
                        client,
                        kinds: strings(&b["kinds"]),
                        features,
                        status,
                    },
                );
            }
            None => {
                out.extend(self.fail_provider_client(client));
                self.providers.retain(|_, p| p.player != player);
            }
        }
        out
    }

    /// A connection closed: its providers go away, its own requests are cancelled downstream.
    pub fn client_gone(&mut self, client: u64, now: Instant) -> Vec<Out> {
        let mut out = self.fail_provider_client(client);
        for p in self.providers.values_mut().filter(|p| p.client == client) {
            p.client = 0;
            p.status = "down".into();
        }
        let mine: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, p)| p.client == client)
            .map(|(rid, _)| *rid)
            .collect();
        for rid in mine {
            let p = self.pending.remove(&rid).unwrap();
            if p.stage != Stage::Cancel {
                out.extend(self.cancel_downstream(rid, &p.provider));
            }
        }
        self.held.retain(|h| h.client != client);
        self.waiters.retain(|w| w.client != client);
        out.extend(self.release(now));
        out
    }

    fn cancel_downstream(&self, rid: u64, provider: &str) -> Vec<Out> {
        match self
            .providers
            .get(provider)
            .map(|p| p.client)
            .filter(|c| *c != 0)
        {
            Some(c) => vec![Out::Send {
                client: c,
                event: "provider.cancel",
                data: json!({ "rid": rid }),
            }],
            None => vec![],
        }
    }

    /// Fails everything sent to (or waiting on) the adapter on `client`: it went away or changed.
    fn fail_provider_client(&mut self, client: u64) -> Vec<Out> {
        let names: BTreeSet<String> = self
            .providers
            .values()
            .filter(|p| p.client == client)
            .map(|p| p.name.clone())
            .collect();
        if names.is_empty() {
            return vec![];
        }
        let gone = |provider: &str| {
            Err(perr(
                "provider_unavailable",
                format!("{provider} went away"),
            ))
        };
        let rids: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, p)| names.contains(&p.provider))
            .map(|(rid, _)| *rid)
            .collect();
        let mut out = Vec::new();
        for rid in rids {
            let p = self.pending.remove(&rid).unwrap();
            out.push(Out::Reply {
                client: p.client,
                id: p.id,
                result: gone(&p.provider),
            });
        }
        let (lost, keep): (Vec<Held>, Vec<Held>) = self
            .held
            .drain(..)
            .partition(|h| names.contains(&h.job.provider));
        self.held = keep;
        for h in lost {
            out.push(Out::Reply {
                client: h.client,
                id: h.id,
                result: gone(&h.job.provider),
            });
        }
        let (lost, keep): (Vec<Waiter>, Vec<Waiter>) = self
            .waiters
            .drain(..)
            .partition(|w| names.contains(&w.provider));
        self.waiters = keep;
        for w in lost {
            out.push(Out::Reply {
                client: w.client,
                id: w.id,
                result: gone(&w.provider),
            });
        }
        out
    }

    pub fn providers(&self) -> Value {
        json!({
            "default": self.default_provider,
            "providers": self.providers.values().map(|p| json!({
                "name": p.name,
                "available": p.status == "ok" && p.client != 0,
                "status": p.status,
                "kinds": p.kinds,
                "features": p.features,
            })).collect::<Vec<_>>(),
        })
    }

    fn check(&self, name: &str, method: &str) -> Result<&Provider, RpcError> {
        let p = self.providers.get(name).ok_or_else(|| {
            perr(
                "provider_unavailable",
                format!("music provider {name} is not registered"),
            )
        })?;
        if p.client == 0 || p.status == "down" {
            return Err(perr(
                "provider_unavailable",
                format!("music provider {name} is not available"),
            ));
        }
        if p.status == "outdated" {
            return Err(perr(
                "provider_outdated",
                format!("{name}: the receiver has no music commands (old build)"),
            ));
        }
        if let Some(f) = feature(method) {
            if !p.features.contains(f) {
                return Err(perr("not_supported", format!("{name} cannot {method}")));
            }
        }
        Ok(p)
    }

    /// `music.<method>` from a client. `None` = answered later through [`Out::Reply`].
    pub fn request(
        &mut self,
        client: u64,
        id: Option<u64>,
        method: &str,
        params: &Value,
        cur: &Current,
        now: Instant,
    ) -> (Option<RpcResult>, Vec<Out>) {
        match self.request_inner(client, id, method, params, cur, now) {
            Ok(out) => (None, out),
            Err(e) => (Some(Err(e)), vec![]),
        }
    }

    fn request_inner(
        &mut self,
        client: u64,
        id: Option<u64>,
        method: &str,
        params: &Value,
        cur: &Current,
        now: Instant,
    ) -> Result<Vec<Out>, RpcError> {
        let job = self.prepare(method, params, cur)?;
        let deadline = now + timeouts(method).0;
        let mut out = Vec::new();
        let seq = is_ordered(method).then(|| {
            self.next_seq += 1;
            self.next_seq - 1
        });
        if method == "play" {
            // The newest play wins at once: older plays (resolving, held or already at the
            // provider) and their `wait: playing` end now, so none of them can start later.
            out.extend(self.supersede_older_plays());
            out.extend(self.supersede_waiters(seq.unwrap_or_default()));
        }
        if method == "enqueue" && self.has_unforwarded() {
            self.held.push(Held {
                client,
                id,
                job,
                seq: seq.unwrap_or_default(),
                deadline,
            });
            return Ok(out);
        }
        out.extend(self.dispatch(client, id, job, seq, deadline, now));
        Ok(out)
    }

    /// Parameters → [`Job`]: validation, `current*` refs from the current item, provider choice.
    fn prepare(&self, method: &str, params: &Value, cur: &Current) -> Result<Job, RpcError> {
        let mut p: Map<String, Value> = match params {
            Value::Null => Map::new(),
            Value::Object(m) => m.clone(),
            _ => return Err(RpcError::bad_params("params must be an object")),
        };
        validate(method, &p)?;
        let explicit = match p.remove("provider") {
            Some(Value::String(s)) => Some(s),
            Some(Value::Null) | None => None,
            Some(_) => return Err(RpcError::bad_params("provider must be a string")),
        };
        let wait = match p.remove("wait") {
            None | Some(Value::Null) => false,
            Some(Value::String(s)) if s == "queued" => false,
            Some(Value::String(s)) if s == "playing" => true,
            Some(_) => return Err(RpcError::bad_params("wait must be queued or playing")),
        };
        if method == "like" && !p.contains_key("ref") {
            p.insert("ref".into(), json!("current"));
        }
        // `current*` refs: the active player's item, served by its provider.
        let mut provider = explicit;
        let mut rel: Option<&'static str> = None;
        if let Some(r) = p.get("ref").and_then(Value::as_str).map(str::to_string) {
            if r == "current" || r.starts_with("current:") {
                let item = cur
                    .item
                    .as_ref()
                    .filter(|i| i["ref"].is_string())
                    .ok_or_else(|| perr("not_found", "nothing is playing"))?;
                if provider.is_none() {
                    provider = cur
                        .player
                        .as_deref()
                        .and_then(|pl| self.provider_of_player(pl))
                        .map(|p| p.name.clone());
                }
                let target = match r.as_str() {
                    "current" => item["ref"].as_str().map(str::to_string),
                    "current:album" => item["album"]["ref"].as_str().map(str::to_string),
                    "current:artist" => item["artists"][0]["ref"].as_str().map(str::to_string),
                    _ => return Err(RpcError::bad_params(format!("unknown ref {r}"))),
                };
                match target {
                    Some(t) => {
                        p.insert("ref".into(), json!(t));
                    }
                    None => {
                        rel = Some(if r == "current:album" {
                            "album"
                        } else {
                            "artist"
                        });
                        p.insert("ref".into(), item["ref"].clone());
                    }
                }
            } else if provider.is_none() {
                // `tidal:album:1` → provider `tidal`, if there is one by that name.
                let prefix = r.split(':').next().unwrap_or("");
                if self.providers.contains_key(prefix) {
                    provider = Some(prefix.to_string());
                }
            }
        }
        let provider = provider.unwrap_or_else(|| self.default_provider.clone());
        self.check(&provider, method)?;
        if rel.is_some() {
            self.check(&provider, "get")?;
        }
        Ok(Job {
            provider,
            method: method.to_string(),
            params: p,
            rel,
            // `wait` only matters for play.
            wait: wait && method == "play",
        })
    }

    /// A play/enqueue still on its way to the provider (resolving, or held behind one).
    fn has_unforwarded(&self) -> bool {
        !self.held.is_empty()
            || self
                .pending
                .values()
                .any(|p| p.seq.is_some() && matches!(p.stage, Stage::Resolve { .. }))
    }

    fn supersede_older_plays(&mut self) -> Vec<Out> {
        let superseded = || Err(perr("superseded", "superseded by a newer play"));
        let mut out = Vec::new();
        let rids: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, p)| {
                p.seq.is_some() && matches!(p.stage, Stage::Resolve { .. } | Stage::Play { .. })
            })
            .map(|(rid, _)| *rid)
            .collect();
        for rid in rids {
            let p = self.pending.remove(&rid).unwrap();
            out.extend(self.cancel_downstream(rid, &p.provider));
            out.push(Out::Reply {
                client: p.client,
                id: p.id,
                result: superseded(),
            });
        }
        for h in self.held.drain(..) {
            out.push(Out::Reply {
                client: h.client,
                id: h.id,
                result: superseded(),
            });
        }
        out
    }

    /// Held enqueues go out once no older play/enqueue is still resolving.
    fn release(&mut self, now: Instant) -> Vec<Out> {
        let mut out = Vec::new();
        while !self.held.is_empty()
            && !self
                .pending
                .values()
                .any(|p| p.seq.is_some() && matches!(p.stage, Stage::Resolve { .. }))
        {
            let h = self.held.remove(0);
            if let Err(e) = self.check(&h.job.provider, &h.job.method) {
                out.push(Out::Reply {
                    client: h.client,
                    id: h.id,
                    result: Err(e),
                });
                continue;
            }
            out.extend(self.dispatch(h.client, h.id, h.job, Some(h.seq), h.deadline, now));
        }
        out
    }

    /// Sends a job: its `get` first if it still needs resolving, else the request itself.
    fn dispatch(
        &mut self,
        client: u64,
        id: Option<u64>,
        job: Job,
        seq: Option<u64>,
        deadline: Instant,
        now: Instant,
    ) -> Vec<Out> {
        let margin = timeouts(&job.method).1;
        let provider = job.provider.clone();
        if let Some(rel) = job.rel {
            let params = json!({ "ref": job.params["ref"] });
            let stage = Stage::Resolve { rel, job };
            return self.send(
                client, id, &provider, "get", params, stage, seq, deadline, margin, now,
            );
        }
        let mut out = Vec::new();
        if job.method == "play" {
            // A newer play is about to replace the queue: older `wait: playing` end here.
            out.extend(self.supersede_waiters(seq.unwrap_or_default()));
        }
        let stage = if job.method == "play" {
            Stage::Play { wait: job.wait }
        } else {
            Stage::Forward
        };
        let method = job.method.clone();
        out.extend(self.send(
            client,
            id,
            &provider,
            &method,
            Value::Object(job.params),
            stage,
            seq,
            deadline,
            margin,
            now,
        ));
        out
    }

    fn supersede_waiters(&mut self, seq: u64) -> Vec<Out> {
        let (old, keep): (Vec<Waiter>, Vec<Waiter>) =
            self.waiters.drain(..).partition(|w| w.seq < seq);
        self.waiters = keep;
        old.into_iter()
            .map(|w| Out::Reply {
                client: w.client,
                id: w.id,
                result: Err(perr("superseded", "superseded by a newer play")),
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn send(
        &mut self,
        client: u64,
        id: Option<u64>,
        provider: &str,
        method: &str,
        params: Value,
        stage: Stage,
        seq: Option<u64>,
        deadline: Instant,
        margin: Duration,
        now: Instant,
    ) -> Vec<Out> {
        let left = deadline.saturating_duration_since(now);
        if left.is_zero() {
            return vec![Out::Reply {
                client,
                id,
                result: Err(perr("timeout", format!("{method}: no time left"))),
            }];
        }
        // What is left of the client's deadline, minus the margin for the way back.
        let adapter = left
            .saturating_sub(margin)
            .max(Duration::from_millis(1000).min(left));
        let rid = self.next_rid;
        self.next_rid += 1;
        let pclient = self.providers[provider].client;
        self.pending.insert(
            rid,
            Pending {
                client,
                id,
                provider: provider.to_string(),
                method: method.to_string(),
                stage,
                deadline,
                seq,
                baseline: self.starts,
            },
        );
        vec![Out::Send {
            client: pclient,
            event: "provider.request",
            data: json!({ "rid": rid, "method": method, "params": params,
                          "deadline_ms": adapter.as_millis() as u64 }),
        }]
    }

    /// `media.command` seek/restart/shuffle/repeat: to the active player's provider.
    pub fn transport(
        &mut self,
        client: u64,
        id: Option<u64>,
        cmd: &str,
        params: &Value,
        player: Option<&str>,
        now: Instant,
    ) -> (Option<RpcResult>, Vec<Out>) {
        let r = (|| {
            let player = player.ok_or_else(|| RpcError::refused("no player"))?;
            let name = self
                .provider_of_player(player)
                .map(|p| p.name.clone())
                .ok_or_else(|| perr("not_supported", format!("player {player} cannot {cmd}")))?;
            self.check(&name, cmd)?;
            let mut p = Map::new();
            match cmd {
                "seek" => {
                    let pos = params["position_ms"].as_u64();
                    let delta = params["delta_ms"].as_i64();
                    match (pos, delta) {
                        (Some(v), None) => p.insert("position_ms".into(), json!(v)),
                        (None, Some(v)) => p.insert("delta_ms".into(), json!(v)),
                        _ => {
                            return Err(RpcError::bad_params("seek takes position_ms or delta_ms"))
                        }
                    };
                }
                "shuffle" => {
                    let on = params["on"]
                        .as_bool()
                        .ok_or_else(|| RpcError::bad_params("shuffle takes on: bool"))?;
                    p.insert("on".into(), json!(on));
                }
                "repeat" => {
                    let m = params["mode"].as_str().unwrap_or("");
                    if !["off", "all", "one"].contains(&m) {
                        return Err(RpcError::bad_params("repeat mode: off|all|one"));
                    }
                    p.insert("mode".into(), json!(m));
                }
                _ => {}
            }
            let (timeout, margin) = timeouts(cmd);
            Ok(self.send(
                client,
                id,
                &name,
                cmd,
                Value::Object(p),
                Stage::Forward,
                None,
                now + timeout,
                margin,
                now,
            ))
        })();
        match r {
            Ok(out) => (None, out),
            Err(e) => (Some(Err(e)), vec![]),
        }
    }

    /// `music.cancel {id}`: cancels the caller's own request `id`. Answered at once when the
    /// request has not reached the provider (or is past it); otherwise the provider decides —
    /// it may already have applied it — and the answer is deferred (`None`): `{cancelled}`
    /// comes with its decision, and a request it did not cancel keeps its real result.
    pub fn cancel(
        &mut self,
        client: u64,
        id: Option<u64>,
        target: u64,
        now: Instant,
    ) -> (Option<RpcResult>, Vec<Out>) {
        let mut out = Vec::new();
        let cancelled = || Err(perr("cancelled", "cancelled"));
        let mut answer: Option<bool> = None;
        let rids: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, p)| p.client == client && p.id == Some(target) && p.stage != Stage::Cancel)
            .map(|(rid, _)| *rid)
            .collect();
        for rid in rids {
            let resolving = matches!(self.pending[&rid].stage, Stage::Resolve { .. });
            let provider_client = self
                .providers
                .get(&self.pending[&rid].provider)
                .map(|p| p.client)
                .filter(|c| *c != 0);
            if resolving {
                // Only its `get` is out: the request itself never reached the provider.
                let p = self.pending.remove(&rid).unwrap();
                out.extend(self.cancel_downstream(rid, &p.provider));
                out.push(Out::Reply {
                    client,
                    id: p.id,
                    result: cancelled(),
                });
                answer = Some(true);
                continue;
            }
            let Some(adapter) = provider_client else {
                answer.get_or_insert(false); // it fails on its own (provider away)
                continue;
            };
            let provider = self.pending[&rid].provider.clone();
            let crid = self.next_rid;
            self.next_rid += 1;
            self.pending.insert(
                crid,
                Pending {
                    client,
                    id,
                    provider,
                    method: "cancel".into(),
                    stage: Stage::Cancel,
                    deadline: now + CANCEL_DECISION,
                    seq: None,
                    baseline: self.starts,
                },
            );
            out.push(Out::Send {
                client: adapter,
                event: "provider.cancel",
                data: json!({ "rid": rid, "reply": crid }),
            });
            out.extend(self.release(now));
            return (None, out);
        }
        let (gone, keep): (Vec<Held>, Vec<Held>) = self
            .held
            .drain(..)
            .partition(|h| h.client == client && h.id == Some(target));
        self.held = keep;
        for h in gone {
            answer = Some(true);
            out.push(Out::Reply {
                client,
                id: h.id,
                result: cancelled(),
            });
        }
        // Waiting for the sound: the play already happened. Too late to cancel; the play is
        // answered with what it did.
        let (gone, keep): (Vec<Waiter>, Vec<Waiter>) = self
            .waiters
            .drain(..)
            .partition(|w| w.client == client && w.id == Some(target));
        self.waiters = keep;
        for w in gone {
            answer.get_or_insert(false);
            let mut r = w.result;
            r["playing"] = json!(false);
            out.push(Out::Reply {
                client,
                id: w.id,
                result: Ok(r),
            });
        }
        out.extend(self.release(now));
        (
            Some(Ok(json!({ "cancelled": answer.unwrap_or(false) }))),
            out,
        )
    }

    /// `provider.reply {rid, result | error}` from the adapter on `client`.
    pub fn reply(
        &mut self,
        client: u64,
        rid: u64,
        result: Option<Value>,
        error: Option<&Value>,
        now: Instant,
    ) -> Vec<Out> {
        let Some(p) = self.pending.get(&rid) else {
            return vec![]; // cancelled, superseded or timed out meanwhile
        };
        if self.providers.get(&p.provider).map(|x| x.client) != Some(client) {
            log::warn!("provider.reply {rid} from the wrong client");
            return vec![];
        }
        let p = self.pending.remove(&rid).unwrap();
        if let Some(e) = error {
            let mut out = vec![Out::Reply {
                client: p.client,
                id: p.id,
                result: Err(from_provider(e)),
            }];
            out.extend(self.release(now));
            return out;
        }
        let mut result = result.unwrap_or(Value::Null);
        match p.stage {
            Stage::Forward => {
                if p.method == "search" && result.is_object() {
                    result["provider"] = json!(p.provider);
                }
                vec![Out::Reply {
                    client: p.client,
                    id: p.id,
                    result: Ok(result),
                }]
            }
            Stage::Play { wait: false } => vec![Out::Reply {
                client: p.client,
                id: p.id,
                result: Ok(result),
            }],
            Stage::Play { wait: true } => {
                let player = self
                    .providers
                    .get(&p.provider)
                    .map(|x| x.player.clone())
                    .unwrap_or_default();
                let refs = |v: &Value| v["ref"].as_str().map(str::to_string);
                self.waiters.push(Waiter {
                    client: p.client,
                    id: p.id,
                    now_ref: refs(&result["now"]),
                    context_ref: refs(&result["context"]),
                    result,
                    player: player.clone(),
                    provider: p.provider,
                    // Up to WAIT_PLAYING more, but never past the request's own budget + it.
                    deadline: (now + WAIT_PLAYING).min(p.deadline + WAIT_PLAYING),
                    seq: p.seq.unwrap_or_default(),
                    baseline: p.baseline,
                });
                // The sound may have started before the answer came.
                self.check_waiters(&player)
            }
            // The provider's decision on a `music.cancel`. When it cancelled, the target gets its
            // own "cancelled" answer from the provider: not answered here.
            Stage::Cancel => vec![Out::Reply {
                client: p.client,
                id: p.id,
                result: Ok(json!({ "cancelled": result["cancelled"].as_bool().unwrap_or(false) })),
            }],
            Stage::Resolve { rel, mut job } => {
                let target = match rel {
                    "album" => result["album"]["ref"].as_str(),
                    _ => result["artists"][0]["ref"].as_str(),
                };
                let mut out = match target {
                    None => vec![Out::Reply {
                        client: p.client,
                        id: p.id,
                        result: Err(perr("not_found", format!("the current track has no {rel}"))),
                    }],
                    Some(t) => {
                        job.params.insert("ref".into(), json!(t));
                        job.rel = None;
                        match self.check(&job.provider, &job.method) {
                            // Same request, same deadline and order: only what is left of it.
                            Ok(_) => self.dispatch(p.client, p.id, job, p.seq, p.deadline, now),
                            Err(e) => vec![Out::Reply {
                                client: p.client,
                                id: p.id,
                                result: Err(e),
                            }],
                        }
                    }
                };
                out.extend(self.release(now));
                out
            }
        }
    }

    /// `provider.error` from an adapter: broadcast, and end `wait: playing` on a hard error.
    pub fn provider_error(&mut self, client: u64, data: &Value) -> Vec<Out> {
        let Some(name) = self
            .providers
            .values()
            .find(|p| p.client == client)
            .map(|p| p.name.clone())
        else {
            return vec![];
        };
        let mut ev = json!({
            "provider": name,
            "reason": data["reason"].as_str().unwrap_or("provider_error"),
            "message": data["message"].as_str().unwrap_or(""),
            "skipped": data["skipped"].as_bool().unwrap_or(false),
        });
        if data["ref"].is_string() {
            ev["ref"] = data["ref"].clone();
        }
        let mut out = vec![];
        // A skipped track only informs: the next one may still start (see `check_waiters`).
        if !ev["skipped"].as_bool().unwrap_or(false) {
            let (gone, keep): (Vec<Waiter>, Vec<Waiter>) =
                self.waiters.drain(..).partition(|w| w.provider == name);
            self.waiters = keep;
            for w in gone {
                out.push(Out::Reply {
                    client: w.client,
                    id: w.id,
                    result: Err(from_provider(&ev)),
                });
            }
        }
        out.push(Out::Emit {
            event: "music.error",
            data: ev,
        });
        out
    }

    /// A player's state: `playing`, its current item and context refs. Completes `wait:
    /// playing` when the play's sound starts.
    pub fn player_changed(
        &mut self,
        player: &str,
        playing: bool,
        item_ref: Option<&str>,
        context_ref: Option<&str>,
    ) -> Vec<Out> {
        let seen = self.seen.entry(player.to_string()).or_default();
        if playing && !seen.playing {
            self.starts += 1;
            seen.start = self.starts;
            seen.start_item = item_ref.map(str::to_string);
            seen.start_context = context_ref.map(str::to_string);
        }
        seen.playing = playing;
        self.check_waiters(player)
    }

    /// A waiter is done when its player started playing (a transition, not a state left over
    /// from the previous queue) with the play's first track, or — the first track was skipped
    /// — with another track of the play's context after the play was answered.
    fn check_waiters(&mut self, player: &str) -> Vec<Out> {
        let Some(seen) = self.seen.get(player).filter(|s| s.playing).cloned() else {
            return vec![];
        };
        let (done, keep): (Vec<Waiter>, Vec<Waiter>) = self.waiters.drain(..).partition(|w| {
            w.player == player
                && seen.start > w.baseline
                && (w.now_ref.is_none() && w.context_ref.is_none()
                    || (w.now_ref.is_some() && seen.start_item == w.now_ref)
                    || (w.context_ref.is_some() && seen.start_context == w.context_ref))
        });
        self.waiters = keep;
        done.into_iter()
            .map(|w| {
                let mut r = w.result;
                r["playing"] = json!(true);
                if let Some(i) = seen
                    .start_item
                    .as_ref()
                    .filter(|i| Some(*i) != w.now_ref.as_ref())
                {
                    r["playing_ref"] = json!(i); // the first track was skipped
                }
                Out::Reply {
                    client: w.client,
                    id: w.id,
                    result: Ok(r),
                }
            })
            .collect()
    }

    pub fn tick(&mut self, now: Instant) -> Vec<Out> {
        let mut out = Vec::new();
        let late: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, p)| p.deadline <= now)
            .map(|(rid, _)| *rid)
            .collect();
        for rid in late {
            let p = self.pending.remove(&rid).unwrap();
            if p.stage != Stage::Cancel {
                out.extend(self.cancel_downstream(rid, &p.provider));
            }
            out.push(Out::Reply {
                client: p.client,
                id: p.id,
                result: Err(perr(
                    "timeout",
                    format!("{}: {} did not answer in time", p.method, p.provider),
                )),
            });
        }
        let (late, keep): (Vec<Held>, Vec<Held>) =
            self.held.drain(..).partition(|h| h.deadline <= now);
        self.held = keep;
        for h in late {
            out.push(Out::Reply {
                client: h.client,
                id: h.id,
                result: Err(perr(
                    "timeout",
                    "enqueue: waited too long for the play before it",
                )),
            });
        }
        let (late, keep): (Vec<Waiter>, Vec<Waiter>) =
            self.waiters.drain(..).partition(|w| w.deadline <= now);
        self.waiters = keep;
        for w in late {
            // The queue is there, the sound is not (yet): answer with what we have.
            let mut r = w.result;
            r["playing"] = json!(false);
            out.push(Out::Reply {
                client: w.client,
                id: w.id,
                result: Ok(r),
            });
        }
        out.extend(self.release(now));
        out
    }
}

/// Cheap parameter checks; the provider validates the rest.
fn validate(method: &str, p: &Map<String, Value>) -> Result<(), RpcError> {
    let s = |k: &str| p.get(k).and_then(Value::as_str).map(str::trim);
    let has_query = s("query").is_some_and(|q| !q.is_empty())
        || p.get("alt_queries")
            .and_then(Value::as_array)
            .is_some_and(|a| {
                a.iter()
                    .any(|q| q.as_str().is_some_and(|q| !q.trim().is_empty()))
            });
    if let Some(q) = s("query") {
        if q.chars().count() > 200 {
            return Err(RpcError::bad_params("query is longer than 200 characters"));
        }
    }
    match method {
        "search" if !has_query => Err(RpcError::bad_params("search needs a query")),
        "get" | "list" if s("ref").is_none_or(str::is_empty) => {
            Err(RpcError::bad_params(format!("{method} needs a ref")))
        }
        "play" | "enqueue" => {
            let has_ref = s("ref").is_some_and(|r| !r.is_empty());
            if has_ref == has_query {
                Err(RpcError::bad_params(format!(
                    "{method} needs exactly one of ref or query"
                )))
            } else {
                Ok(())
            }
        }
        "like" if !p.get("on").is_some_and(Value::is_boolean) => {
            Err(RpcError::bad_params("like needs on: true|false"))
        }
        "search" | "get" | "list" | "queue" | "like" => Ok(()),
        _ => Err(RpcError::no_method(&format!("music.{method}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADAPTER: u64 = 7;
    const LLMD: u64 = 3;

    fn music() -> Music {
        let mut m = Music::new("tidal");
        m.register(
            ADAPTER,
            "tidal",
            Some(&json!({"name": "tidal", "kinds": ["track", "album"],
                          "features": ["search", "get", "list", "play", "enqueue", "queue", "like", "seek"]})),
        );
        m
    }

    fn sent(out: &[Out]) -> Vec<(u64, &'static str, Value)> {
        out.iter()
            .filter_map(|o| match o {
                Out::Send {
                    client,
                    event,
                    data,
                } => Some((*client, *event, data.clone())),
                _ => None,
            })
            .collect()
    }

    fn replies(out: &[Out]) -> Vec<(u64, Option<u64>, RpcResult)> {
        out.iter()
            .filter_map(|o| match o {
                Out::Reply { client, id, result } => Some((*client, *id, result.clone())),
                _ => None,
            })
            .collect()
    }

    fn reason(r: &RpcResult) -> String {
        r.as_ref().unwrap_err().data.as_ref().unwrap()["reason"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn search_roundtrip_adds_provider() {
        let mut m = music();
        let t = Instant::now();
        let (r, out) = m.request(
            LLMD,
            Some(1),
            "search",
            &json!({"query": "creep", "limit": 3}),
            &Current::default(),
            t,
        );
        assert!(r.is_none());
        let s = sent(&out);
        assert_eq!(s[0].0, ADAPTER);
        assert_eq!(s[0].1, "provider.request");
        assert_eq!(s[0].2["method"], "search");
        assert_eq!(s[0].2["params"], json!({"query": "creep", "limit": 3}));
        assert_eq!(s[0].2["deadline_ms"], 12000);
        let rid = s[0].2["rid"].as_u64().unwrap();
        let out = m.reply(
            ADAPTER,
            rid,
            Some(json!({"query": "creep", "top_hit": null})),
            None,
            t,
        );
        let r = replies(&out);
        assert_eq!(r[0].0, LLMD);
        assert_eq!(r[0].2.as_ref().unwrap()["provider"], "tidal");
        // A late duplicate is ignored.
        assert!(m.reply(ADAPTER, rid, Some(json!({})), None, t).is_empty());
    }

    #[test]
    fn validation_and_availability() {
        let mut m = music();
        let t = Instant::now();
        let c = Current::default();
        let (r, _) = m.request(LLMD, Some(1), "search", &json!({"query": "  "}), &c, t);
        assert_eq!(r.unwrap().unwrap_err().code, RpcError::BAD_PARAMS);
        let (r, _) = m.request(
            LLMD,
            Some(1),
            "play",
            &json!({"query": "x", "ref": "tidal:track:1"}),
            &c,
            t,
        );
        assert_eq!(r.unwrap().unwrap_err().code, RpcError::BAD_PARAMS);
        let (r, _) = m.request(
            LLMD,
            Some(1),
            "search",
            &json!({"query": "x", "provider": "spotify"}),
            &c,
            t,
        );
        assert_eq!(reason(&r.unwrap()), "provider_unavailable");
        // Receiver without the commands.
        m.register(
            ADAPTER,
            "tidal",
            Some(&json!({"name": "tidal", "features": [], "status": "outdated"})),
        );
        let (r, _) = m.request(LLMD, Some(1), "search", &json!({"query": "x"}), &c, t);
        assert_eq!(reason(&r.unwrap()), "provider_outdated");
        m.register(
            ADAPTER,
            "tidal",
            Some(&json!({"name": "tidal", "features": ["search"]})),
        );
        let (r, _) = m.request(
            LLMD,
            Some(1),
            "like",
            &json!({"on": true, "ref": "tidal:track:1"}),
            &c,
            t,
        );
        assert_eq!(reason(&r.unwrap()), "not_supported");
        let (r, _) = m.request(LLMD, Some(1), "frobnicate", &json!({}), &c, t);
        assert_eq!(r.unwrap().unwrap_err().code, RpcError::NO_METHOD);
    }

    #[test]
    fn provider_error_and_timeout() {
        let mut m = music();
        let t = Instant::now();
        let c = Current::default();
        let (_, out) = m.request(
            LLMD,
            Some(5),
            "get",
            &json!({"ref": "tidal:album:1"}),
            &c,
            t,
        );
        let rid = sent(&out)[0].2["rid"].as_u64().unwrap();
        let out = m.reply(ADAPTER, rid, None, Some(&json!({"reason": "rate_limited", "message": "slow down", "retryable": true, "retry_after_ms": 3000})), t);
        let r = &replies(&out)[0].2;
        let d = r.as_ref().unwrap_err().data.clone().unwrap();
        assert_eq!(
            d,
            json!({"reason": "rate_limited", "retryable": true, "retry_after_ms": 3000})
        );
        assert_eq!(r.as_ref().unwrap_err().code, RpcError::PROVIDER);

        let (_, out) = m.request(LLMD, Some(6), "play", &json!({"query": "x"}), &c, t);
        assert_eq!(sent(&out)[0].2["deadline_ms"], 15000);
        assert_eq!(m.next_deadline(), Some(t + Duration::from_secs(20)));
        assert!(m.tick(t + Duration::from_secs(19)).is_empty());
        let out = m.tick(t + Duration::from_secs(20));
        assert_eq!(sent(&out)[0].1, "provider.cancel");
        assert_eq!(reason(&replies(&out)[0].2), "timeout");
    }

    #[test]
    fn disconnects_both_ways() {
        let mut m = music();
        let t = Instant::now();
        let c = Current::default();
        let (_, out) = m.request(LLMD, Some(1), "search", &json!({"query": "x"}), &c, t);
        let rid = sent(&out)[0].2["rid"].as_u64().unwrap();
        // The asker leaves: the provider is told to cancel.
        let out = m.client_gone(LLMD, t);
        assert_eq!(
            sent(&out),
            vec![(ADAPTER, "provider.cancel", json!({"rid": rid}))]
        );
        // The provider leaves: pending requests fail.
        m.request(LLMD, Some(2), "search", &json!({"query": "x"}), &c, t);
        let out = m.client_gone(ADAPTER, t);
        assert_eq!(reason(&replies(&out)[0].2), "provider_unavailable");
        let (r, _) = m.request(LLMD, Some(3), "search", &json!({"query": "x"}), &c, t);
        assert_eq!(reason(&r.unwrap()), "provider_unavailable");
        assert_eq!(m.providers()["providers"][0]["available"], false);
    }

    #[test]
    fn newer_resolving_play_supersedes_a_forwarded_one_at_once() {
        let mut m = music();
        let t = Instant::now();
        let (_, out) = m.request(
            LLMD,
            Some(1),
            "play",
            &json!({"query": "a", "wait": "playing"}),
            &Current::default(),
            t,
        );
        let rid1 = rid_of(&out);
        let (_, out) = m.request(
            LLMD,
            Some(2),
            "play",
            &json!({"ref": "current:artist"}),
            &cur9(),
            t,
        );
        // request 1 ends now, before the newer one even reached the provider
        assert_eq!(
            replies(&out)
                .iter()
                .map(|r| (r.1, reason(&r.2)))
                .collect::<Vec<_>>(),
            vec![(Some(1), "superseded".to_string())]
        );
        assert!(sent(&out)
            .iter()
            .any(|s| s.1 == "provider.cancel" && s.2["rid"] == rid1));
        // its late success is dropped
        assert!(m
            .reply(
                ADAPTER,
                rid1,
                Some(json!({"now": {"ref": "tidal:track:1"}})),
                None,
                t
            )
            .is_empty());
    }

    #[test]
    fn wait_playing_needs_a_start_after_the_play_went_out() {
        let mut m = music();
        let t = Instant::now();
        // the old queue started track 7 (context X) before the new play was sent
        m.player_changed("tidal", true, Some("tidal:track:7"), Some("tidal:album:1"));
        let (_, out) = m.request(
            LLMD,
            Some(1),
            "play",
            &json!({"query": "y", "wait": "playing"}),
            &Current::default(),
            t,
        );
        let rid = rid_of(&out);
        // the answer names the same first track: the old start must not complete the wait
        assert!(m
            .reply(
                ADAPTER,
                rid,
                Some(json!({"now": {"ref": "tidal:track:7"}, "context": {"ref": "tidal:album:2"}})),
                None,
                t
            )
            .is_empty());
        assert!(m
            .player_changed("tidal", true, Some("tidal:track:7"), Some("tidal:album:1"))
            .is_empty());
        assert!(m
            .player_changed("tidal", false, Some("tidal:track:7"), Some("tidal:album:2"))
            .is_empty());
        let out = m.player_changed("tidal", true, Some("tidal:track:7"), Some("tidal:album:2"));
        assert_eq!(replies(&out)[0].2.as_ref().unwrap()["playing"], true);
    }

    #[test]
    fn current_refs() {
        let mut m = music();
        let t = Instant::now();
        m.player_changed("tidal", true, Some("tidal:track:9"), None); // the old queue plays
        let none = Current::default();
        let (r, _) = m.request(
            LLMD,
            Some(1),
            "play",
            &json!({"ref": "current:album"}),
            &none,
            t,
        );
        assert_eq!(reason(&r.unwrap()), "not_found");
        let cur = Current {
            player: Some("tidal".into()),
            item: Some(json!({"ref": "tidal:track:9", "album": {"ref": "tidal:album:3"}})),
        };
        let (_, out) = m.request(
            LLMD,
            Some(1),
            "play",
            &json!({"ref": "current:album"}),
            &cur,
            t,
        );
        assert_eq!(sent(&out)[0].2["params"]["ref"], "tidal:album:3");
        // like defaults to the current track
        let (_, out) = m.request(LLMD, Some(2), "like", &json!({"on": true}), &cur, t);
        assert_eq!(sent(&out)[0].2["params"]["ref"], "tidal:track:9");
        // artist unknown in the item: get the track first, then play its artist
        let (_, out) = m.request(
            LLMD,
            Some(3),
            "play",
            &json!({"ref": "current:artist", "wait": "playing"}),
            &cur,
            t,
        );
        // the play of request 1 (already at the provider) is superseded and cancelled there
        assert_eq!(
            replies(&out)
                .iter()
                .map(|r| (r.1, reason(&r.2)))
                .collect::<Vec<_>>(),
            vec![(Some(1), "superseded".to_string())]
        );
        assert!(sent(&out).iter().any(|s| s.1 == "provider.cancel"));
        let s = &sent(&out)
            .into_iter()
            .find(|s| s.1 == "provider.request")
            .unwrap()
            .2;
        assert_eq!(s["method"], "get");
        assert_eq!(s["params"], json!({"ref": "tidal:track:9"}));
        let rid = s["rid"].as_u64().unwrap();
        let out = m.reply(ADAPTER, rid, Some(json!({"ref": "tidal:track:9", "artists": [{"ref": "tidal:artist:5", "name": "A"}]})), None, t);
        let s = &sent(&out)[0].2;
        assert_eq!(s["method"], "play");
        assert_eq!(s["params"], json!({"ref": "tidal:artist:5"}));
        // ...and the wait survived the second step
        let rid = s["rid"].as_u64().unwrap();
        assert!(m
            .reply(
                ADAPTER,
                rid,
                Some(json!({"now": {"ref": "tidal:track:1"}})),
                None,
                t
            )
            .is_empty());
        // still the old queue sounding (its item already switched): not yet
        assert!(m
            .player_changed("tidal", true, Some("tidal:track:1"), None)
            .is_empty());
        assert!(m
            .player_changed("tidal", false, Some("tidal:track:1"), None)
            .is_empty()); // buffering
        let out = m.player_changed("tidal", true, Some("tidal:track:1"), None);
        assert_eq!(replies(&out)[0].2.as_ref().unwrap()["playing"], true);
    }

    #[test]
    fn wait_playing_ends_on_error_or_timeout() {
        let mut m = music();
        let t = Instant::now();
        let c = Current::default();
        let (_, out) = m.request(
            LLMD,
            Some(1),
            "play",
            &json!({"query": "x", "wait": "playing"}),
            &c,
            t,
        );
        let rid = sent(&out)[0].2["rid"].as_u64().unwrap();
        m.reply(
            ADAPTER,
            rid,
            Some(json!({"now": {"ref": "tidal:track:1"}})),
            None,
            t,
        );
        // A skipped track only informs.
        let out = m.provider_error(
            ADAPTER,
            &json!({"reason": "unavailable", "message": "m", "skipped": true}),
        );
        assert!(replies(&out).is_empty());
        assert!(
            matches!(&out[0], Out::Emit { event: "music.error", data } if data["skipped"] == true)
        );
        let out = m.provider_error(ADAPTER, &json!({"reason": "network", "message": "down"}));
        assert_eq!(reason(&replies(&out)[0].2), "network");

        let (_, out) = m.request(
            LLMD,
            Some(2),
            "play",
            &json!({"query": "x", "wait": "playing"}),
            &c,
            t,
        );
        let rid = sent(&out)[0].2["rid"].as_u64().unwrap();
        m.reply(
            ADAPTER,
            rid,
            Some(json!({"now": {"ref": "tidal:track:1"}})),
            None,
            t,
        );
        let out = m.tick(t + WAIT_PLAYING);
        assert_eq!(replies(&out)[0].2.as_ref().unwrap()["playing"], false);
    }

    #[test]
    fn cancel_and_transport() {
        let mut m = music();
        let t = Instant::now();
        let c = Current::default();
        let (_, out) = m.request(LLMD, Some(4), "search", &json!({"query": "x"}), &c, t);
        let rid = sent(&out)[0].2["rid"].as_u64().unwrap();
        // At the provider: it decides; nothing is answered yet.
        let (r, out) = m.cancel(LLMD, Some(5), 4, t);
        assert!(r.is_none());
        assert!(replies(&out).is_empty());
        let crid = sent(&out)[0].2["reply"].as_u64().unwrap();
        assert_eq!(sent(&out)[0].2, json!({"rid": rid, "reply": crid}));
        // It cancelled: music.cancel says so; the search gets the provider's own "cancelled".
        let out = m.reply(ADAPTER, crid, Some(json!({"cancelled": true})), None, t);
        assert_eq!(
            replies(&out),
            vec![(LLMD, Some(5), Ok(json!({"cancelled": true})))]
        );
        let out = m.reply(
            ADAPTER,
            rid,
            None,
            Some(&json!({"reason": "cancelled", "message": "cancelled"})),
            t,
        );
        assert_eq!(reason(&replies(&out)[0].2), "cancelled");
        // Nothing left to cancel.
        assert_eq!(
            m.cancel(LLMD, Some(6), 4, t).0,
            Some(Ok(json!({"cancelled": false})))
        );

        let (r, out) = m.transport(
            LLMD,
            Some(9),
            "seek",
            &json!({"delta_ms": -10000}),
            Some("tidal"),
            t,
        );
        assert!(r.is_none());
        assert_eq!(sent(&out)[0].2["params"], json!({"delta_ms": -10000}));
        let (r, _) = m.transport(
            LLMD,
            Some(9),
            "repeat",
            &json!({"mode": "twice"}),
            Some("tidal"),
            t,
        );
        assert_eq!(r.unwrap().unwrap_err().code, RpcError::BAD_PARAMS);
        let (r, _) = m.transport(LLMD, Some(9), "restart", &json!({}), Some("radio"), t);
        assert_eq!(reason(&r.unwrap()), "not_supported");
    }

    #[test]
    fn cancel_too_late_keeps_the_real_result() {
        let mut m = music();
        let t = Instant::now();
        let c = Current::default();
        let (_, out) = m.request(LLMD, Some(4), "play", &json!({"query": "x"}), &c, t);
        let rid = sent(&out)[0].2["rid"].as_u64().unwrap();
        let (r, out) = m.cancel(LLMD, Some(5), 4, t);
        assert!(r.is_none());
        let crid = sent(&out)[0].2["reply"].as_u64().unwrap();
        // The receiver had already taken the speaker: not cancelled.
        let out = m.reply(ADAPTER, crid, Some(json!({"cancelled": false})), None, t);
        assert_eq!(
            replies(&out),
            vec![(LLMD, Some(5), Ok(json!({"cancelled": false})))]
        );
        // The play's own result still reaches its caller.
        let out = m.reply(
            ADAPTER,
            rid,
            Some(json!({"now": {"ref": "tidal:track:1"}})),
            None,
            t,
        );
        assert_eq!(replies(&out)[0].1, Some(4));
        assert!(replies(&out)[0].2.is_ok());
    }

    #[test]
    fn cancel_decision_times_out_and_unforwarded_cancels_at_once() {
        let mut m = music();
        let t = Instant::now();
        let c = Current::default();
        m.request(LLMD, Some(4), "search", &json!({"query": "x"}), &c, t);
        let (r, _) = m.cancel(LLMD, Some(5), 4, t);
        assert!(r.is_none());
        let out = m.tick(t + Duration::from_secs(6));
        let rs = replies(&out);
        assert!(rs
            .iter()
            .any(|(_, id, r)| *id == Some(5) && reason(r) == "timeout"));
        // the decision's own timeout does not send a cancel for the cancel
        assert!(!sent(&out).iter().any(|s| s.1 == "provider.cancel"
            && s.2.get("reply").is_none()
            && s.2["rid"] != json!(1)));
        // an unknown request: answered at once
        assert_eq!(
            m.cancel(LLMD, Some(7), 99, t).0,
            Some(Ok(json!({"cancelled": false})))
        );
    }

    #[test]
    fn adapter_replacement_fails_old_requests() {
        let mut m = music();
        let t = Instant::now();
        m.request(
            LLMD,
            Some(1),
            "search",
            &json!({"query": "x"}),
            &Current::default(),
            t,
        );
        let out = m.register(
            8,
            "tidal",
            Some(&json!({"name": "tidal", "features": ["search"]})),
        );
        assert_eq!(reason(&replies(&out)[0].2), "provider_unavailable");
        // Re-registering without a provider block removes the provider.
        m.register(8, "tidal", None);
        assert_eq!(m.providers()["providers"], json!([]));
    }
    fn cur9() -> Current {
        Current {
            player: Some("tidal".into()),
            item: Some(json!({"ref": "tidal:track:9"})), // no album/artist refs: needs a `get`
        }
    }

    fn rid_of(out: &[Out]) -> u64 {
        sent(out).last().unwrap().2["rid"].as_u64().unwrap()
    }

    #[test]
    fn newer_play_supersedes_a_resolving_one() {
        let mut m = music();
        let t = Instant::now();
        let (_, out) = m.request(
            LLMD,
            Some(1),
            "play",
            &json!({"ref": "current:album"}),
            &cur9(),
            t,
        );
        let get = rid_of(&out);
        assert_eq!(sent(&out)[0].2["method"], "get");
        // A newer play while the old one still looks up its album.
        let (_, out) = m.request(
            LLMD,
            Some(2),
            "play",
            &json!({"ref": "tidal:album:7"}),
            &cur9(),
            t,
        );
        let r = replies(&out);
        assert_eq!((r[0].1, reason(&r[0].2).as_str()), (Some(1), "superseded"));
        let s = sent(&out);
        assert_eq!(s[0], (ADAPTER, "provider.cancel", json!({"rid": get})));
        assert_eq!(s[1].2["method"], "play");
        assert_eq!(s[1].2["params"]["ref"], "tidal:album:7");
        // The old lookup answers late: nothing goes out for it.
        let out = m.reply(
            ADAPTER,
            get,
            Some(json!({"album": {"ref": "tidal:album:3"}})),
            None,
            t,
        );
        assert!(out.is_empty());
    }

    #[test]
    fn enqueue_waits_for_an_older_resolving_play() {
        let mut m = music();
        let t = Instant::now();
        let (_, out) = m.request(
            LLMD,
            Some(1),
            "play",
            &json!({"ref": "current:artist"}),
            &cur9(),
            t,
        );
        let get = rid_of(&out);
        let (r, out) = m.request(
            LLMD,
            Some(2),
            "enqueue",
            &json!({"ref": "tidal:track:4"}),
            &cur9(),
            t,
        );
        assert!(r.is_none() && out.is_empty()); // held
        let out = m.reply(
            ADAPTER,
            get,
            Some(json!({"artists": [{"ref": "tidal:artist:5"}]})),
            None,
            t,
        );
        let s = sent(&out);
        assert_eq!(s.len(), 2);
        assert_eq!(
            (s[0].2["method"].as_str(), s[0].2["params"]["ref"].as_str()),
            (Some("play"), Some("tidal:artist:5"))
        );
        assert_eq!(
            (s[1].2["method"].as_str(), s[1].2["params"]["ref"].as_str()),
            (Some("enqueue"), Some("tidal:track:4"))
        );
        // A held enqueue is superseded by a newer play like a resolving one.
        let (_, out) = m.request(
            LLMD,
            Some(3),
            "play",
            &json!({"ref": "current:album"}),
            &cur9(),
            t,
        );
        let get = rid_of(&out);
        m.request(
            LLMD,
            Some(4),
            "enqueue",
            &json!({"ref": "tidal:track:6"}),
            &cur9(),
            t,
        );
        let (_, out) = m.request(
            LLMD,
            Some(5),
            "play",
            &json!({"ref": "tidal:album:8"}),
            &cur9(),
            t,
        );
        let r: Vec<_> = replies(&out)
            .into_iter()
            .map(|(_, id, r)| (id, reason(&r)))
            .collect();
        assert_eq!(
            r,
            vec![
                (Some(3), "superseded".into()),
                (Some(4), "superseded".into())
            ]
        );
        assert!(sent(&out).contains(&(ADAPTER, "provider.cancel", json!({"rid": get}))));
    }

    #[test]
    fn newer_play_ends_an_older_wait() {
        let mut m = music();
        let t = Instant::now();
        let c = Current::default();
        let (_, out) = m.request(
            LLMD,
            Some(1),
            "play",
            &json!({"query": "a", "wait": "playing"}),
            &c,
            t,
        );
        let rid = rid_of(&out);
        m.player_changed("tidal", true, Some("tidal:track:0"), None);
        assert!(m
            .reply(
                ADAPTER,
                rid,
                Some(json!({"now": {"ref": "tidal:track:1"}})),
                None,
                t
            )
            .is_empty());
        let (_, out) = m.request(LLMD, Some(2), "play", &json!({"query": "b"}), &c, t);
        let r = replies(&out);
        assert_eq!((r[0].1, reason(&r[0].2).as_str()), (Some(1), "superseded"));
    }

    #[test]
    fn provider_loss_fails_waiters_at_once() {
        for replace in [false, true] {
            let mut m = music();
            let t = Instant::now();
            let c = Current::default();
            let (_, out) = m.request(
                LLMD,
                Some(1),
                "play",
                &json!({"query": "a", "wait": "playing"}),
                &c,
                t,
            );
            let rid = rid_of(&out);
            m.reply(
                ADAPTER,
                rid,
                Some(json!({"now": {"ref": "tidal:track:1"}})),
                None,
                t,
            );
            let out = if replace {
                m.register(
                    8,
                    "tidal",
                    Some(&json!({"name": "tidal", "features": ["play"]})),
                )
            } else {
                m.client_gone(ADAPTER, t)
            };
            let r = replies(&out);
            assert_eq!(
                (r[0].1, reason(&r[0].2).as_str()),
                (Some(1), "provider_unavailable")
            );
            assert!(m.tick(t + WAIT_PLAYING * 3).is_empty());
        }
    }

    #[test]
    fn wait_playing_survives_a_skipped_first_track() {
        let mut m = music();
        let t = Instant::now();
        let c = Current::default();
        m.player_changed("tidal", true, Some("tidal:track:0"), Some("tidal:album:0"));
        let (_, out) = m.request(
            LLMD,
            Some(1),
            "play",
            &json!({"ref": "tidal:album:3", "wait": "playing"}),
            &c,
            t,
        );
        let rid = rid_of(&out);
        let res = json!({"now": {"ref": "tidal:track:31"}, "context": {"ref": "tidal:album:3"}});
        assert!(m.reply(ADAPTER, rid, Some(res), None, t).is_empty());
        // Item and context switch while the old track still sounds: not yet.
        assert!(m
            .player_changed("tidal", true, Some("tidal:track:31"), Some("tidal:album:3"))
            .is_empty());
        // Track 31 fails and is skipped; 32 starts.
        m.player_changed(
            "tidal",
            false,
            Some("tidal:track:31"),
            Some("tidal:album:3"),
        );
        let out = m.provider_error(ADAPTER, &json!({"reason": "unavailable", "message": "m", "ref": "tidal:track:31", "skipped": true}));
        assert!(replies(&out).is_empty());
        let out = m.player_changed("tidal", true, Some("tidal:track:32"), Some("tidal:album:3"));
        let r = replies(&out)[0].2.clone().unwrap();
        assert_eq!(
            (r["playing"].clone(), r["playing_ref"].clone()),
            (json!(true), json!("tidal:track:32"))
        );
    }

    #[test]
    fn one_deadline_across_resolution_and_wait() {
        let mut m = music();
        let t = Instant::now();
        let (_, out) = m.request(
            LLMD,
            Some(1),
            "play",
            &json!({"ref": "current:album", "wait": "playing"}),
            &cur9(),
            t,
        );
        assert_eq!(sent(&out)[0].2["deadline_ms"], 15000); // the get: 20 s budget - 5 s margin
        let get = rid_of(&out);
        let t11 = t + Duration::from_secs(11);
        let out = m.reply(
            ADAPTER,
            get,
            Some(json!({"album": {"ref": "tidal:album:3"}})),
            None,
            t11,
        );
        assert_eq!(sent(&out)[0].2["deadline_ms"], 4000); // 9 s left - 5 s margin
        assert_eq!(m.next_deadline(), Some(t + Duration::from_secs(20)));
        let rid = rid_of(&out);
        // Answered at 19 s: the wait may last until 20 + 15 s, not 19 + 15 + more.
        let t19 = t + Duration::from_secs(19);
        m.reply(
            ADAPTER,
            rid,
            Some(json!({"now": {"ref": "tidal:track:1"}})),
            None,
            t19,
        );
        assert_eq!(m.next_deadline(), Some(t19 + WAIT_PLAYING));
        // Answered late in its budget, the play still times out at 20 s overall.
        let (_, out) = m.request(
            LLMD,
            Some(2),
            "play",
            &json!({"ref": "current:album"}),
            &cur9(),
            t,
        );
        let get = rid_of(&out);
        let out = m.reply(
            ADAPTER,
            get,
            Some(json!({"album": {"ref": "tidal:album:3"}})),
            None,
            t + Duration::from_millis(19_500),
        );
        assert_eq!(sent(&out)[0].2["deadline_ms"], 500);
        let out = m.tick(t + Duration::from_secs(20));
        assert!(replies(&out)
            .iter()
            .any(|(_, id, r)| *id == Some(2) && reason(r) == "timeout"));
    }
}
