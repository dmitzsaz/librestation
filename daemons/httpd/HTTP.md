# ls-httpd

The app connects to `127.0.0.1:8484` through an SSH tunnel over Bluetooth
(`ls-bled`). This is the default binding. LAN access is opt-in.

**There is no HTTP authentication or TLS.** Anyone with network access can read
assistant history, control the station and change Wi-Fi settings. Wi-Fi credentials
travel in clear text. Only enable LAN access on a trusted network. Checks on peer
addresses and browser headers do not authenticate clients.

## Requests

JSON in and out under `/api/v1`. Errors: `{"error": {"code", "message", "data"?}}` with the
daemon's code; HTTP 400 bad parameters, 409 refused, 502 music provider, 503 the daemon is away,
504 it did not answer.

| Path | Methods | |
|---|---|---|
| `/info` | GET | id, name, version, uptime, memory, disk, temperature, daemons |
| `/name` | PUT | `{"name"}`: the Bluetooth name of the station, announced over mDNS too |
| `/state` | GET | everything below that changes, in one object |
| `/events` | WebSocket | the state, then changes |
| `/volume` | PUT | `{"level"?: 0–100, "muted"?}` |
| `/room-correction` | GET PUT | Read the adaptive music filter or set `{"enabled":true}` or `{"enabled":false}`. |
| `/volume/step` | POST | `{"steps": ±n}` |
| `/dnd` | PUT | `{"on": true, false, or null = schedule}` |
| `/brightness` | PUT | `{"level": 0–255, or null = automatic}` |
| `/ambient` | PUT | `{"on"?, "color"?: [r,g,b,w], "brightness"?: 0–1, "effect"?}` |
| `/ring` | PUT | `{"style": "auto"…"off"}` |
| `/media` | POST | `{"cmd":"play_pause","player"?}` or another player command, including `seek`, `restart`, `shuffle`, `repeat` |
| `/music/<method>` | POST | `providers`, `search`, `get`, `list`, `play`, `enqueue`, `queue`, `like` |
| `/music/seek`, `/music/restart`, `/music/shuffle`, `/music/repeat` | POST | Aliases for `/media`. The path supplies `cmd`. |
| `/timers`, `/timers/<id>` | GET POST, DELETE | `{"minutes"?, "seconds"?, "label"?}` |
| `/alarms`, `/alarms/<id>` | GET POST, PATCH DELETE | `{"time", "date"?, "weekdays"?, "label"?, "enabled"?}` |
| `/timers/dismiss`, `/alarms/dismiss` | POST | stop the ringing |
| `/assistant` | GET | state, history, last error |
| `/assistant/activate`, `/assistant/cancel` | POST | start or end a conversation |
| `/tidal` | GET PATCH | the TIDAL Connect receiver: `{"enabled"?, "name"?}` |
| `/wifi` | GET | link and saved networks |
| `/wifi/scan` | POST | access points in range |
| `/wifi/networks`, `/wifi/networks/<ssid>` | PUT, DELETE | `{"ssid", "password"? or "open": true, "connect"?}`; a saved network takes no password |
| `/usb` | GET PUT | `{"host": bool}`, for the next boot |
| `/mcp`, `/mcp/<name>` | GET, PUT | `{"enabled": bool}` |
| `/settings` | GET PATCH | see below |
| `/timezones` | GET | Array of IANA names and `UTC` supported by the station |

`/events` sends `{"type":"state","state":{…}}`, then `{"type":"patch","key":"volume","value":{…}}`.
The part of a daemon that is away is `null`.

Both methods return the same object as the `room_correction` part of
`/state` and `/events`. Only `enabled` persists. The `profile` names the
speaker model. Each entry in `bands` gives the center `hz` and the current
target `gain_db` for one filter, including while bypassed. `updates` counts
changes to these targets since mediad started. `analyzer_available` means
that a compatible capture service is connected. Muting the microphones
pauses learning and keeps the last targets in memory.

The state is null and the endpoint returns 409 when mediad runs
without speakers, the profile is invalid, or neither an analyzer nor a learned curve
is available. If the analyzer disconnects before the first update, a PUT
can still turn off a saved enabled switch and returns null. A broken switch
file defaults to off. Invalid PUT fields return 422. See
[music output and room analysis](../../deploy/alsa/room/ROOM.md).

`/frames` (WebSocket) shows what the LEDs do, up to 50 times a second: `{"t", "ring", "screen", "light"}`.
The first message has everything, the next ones only what changed. `t` is the station's time in ms,
for playing the frames back evenly; the rest is base64, one byte a value: `ring` 36 RGB LEDs, linear;
`screen` 21×12 levels and `light` 12 RGB zones of the rear light, both before their gamma (2.2 and 2).
`/frames?every=100` sends the whole picture at most once in 100 ms, for slow links.

`/settings` forwards updates to each owner. Clock format and DND schedules
apply in `maind` without closing the voice stream. Voice and language changes
apply to the next conversation. The AirPlay adapter can restart its receiver
independently. The `airplay` part of `/state` distinguishes enabled, ready and
the most recent startup error. Updates spanning multiple owners are sequential.

### City and time zone

`PATCH /api/v1/settings` accepts either or both fields, for example
`{"city":"Лиссабон","timezone":"Europe/Lisbon"}`. The city is used for local
forecasts. Use 2–64 characters, with letters, single spaces, hyphens and
apostrophes. The time zone controls the clock, alarms and DND schedule. Choose
it from `GET /api/v1/timezones`. Each setting takes effect immediately.

An omitted field stays unchanged. An empty string restores automatic detection
for that field. `GET /api/v1/settings` returns the stored overrides, with
`""` for automatic mode. The `geo` part of `/state` and `/events` includes the
provider result in `geo`, the optional `city_override` and the selected
`home_timezone`. On stations with a legacy fixed `utc_offset_minutes`, that
offset takes precedence until the next explicit `timezone` update.

### Wake word

`GET /api/v1/settings` returns the selected `wake_word` ID and a read-only
`wake_word_options` array of `{id, label}` entries. Display the labels supplied
by the station. Hide the picker if the list is missing or has fewer than two
choices. The `custom` ID uses the existing local model configuration, including
any personal verifier. Orion firmware can offer `alisa`, `yasmina` and `yandex`.

Send `{"wake_word":"alisa"}` to `PATCH /api/v1/settings`. The response contains
the updated `settings` object. The station activates one choice at a time,
without restarting voice capture or changing the assistant provider. A failed
load keeps the previous selection. To restore the local models, select `custom`.

Switching TIDAL Connect off stops its receiver and sets the local marker
`/data/librestation/var/tidal-off`.

### Rear light

Send `[r,g,b,0]` to `PUT /api/v1/ambient` for a normal color. When
`ambient.native_white` is true, the station moves the common part of the three
linear RGB levels to the white LEDs after brightness, effects and transitions.
Saturated colors with a zero channel stay on RGB. A nonzero fourth component
requests additional white and takes priority over automatic mixing.
The reported color remains the requested value. The frame preview and devices
without native white continue to combine white into RGB.

## Configuration

To expose the API on a trusted LAN, edit `/data/librestation/etc/httpd.json`
and restart `ls-httpd`. For example

```json
{ "listen": "0.0.0.0:8484", "name": "LibreStation", "mdns": true }
```

With mDNS enabled the service advertises `_librestation._tcp` with TXT keys
`id`, `name`, `api=1` and `v`. The configured name is a fallback until Bluetooth
provides one. The installer preserves existing settings.
