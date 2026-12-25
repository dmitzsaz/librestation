# Librestation and Home Assistant

For Orion's built-in Zigbee coordinator and Thread radio, see the separate
[Zigbee2MQTT and OpenThread Border Router setup](../radiod/HOME_ASSISTANT.md).

The [Home Assistant component](https://github.com/dmitzsaz/librestation-hass) opens one local TLS WebSocket to the station. The speaker needs no Home Assistant account or access token. Matter pairing and room assignments stay in Home Assistant.

## Pairing

Build and deploy the workspace with the standard install script. Run these commands on the station.

```sh
/data/librestation/bin/hassd pair
/etc/init.d/S96librestation start-hassd
```

The first command creates a device identity in `/data/librestation/etc/hassd.json` with mode 0600. It always prints the current pairing code. Treat that code as a secret. The JSON file stays on the station across deployments. It contains the private key, certificate, random token and listener address (default `0.0.0.0:9231`). The boot script starts the service only if the file exists. Keep the port local to the home network.

To revoke access, stop the supervisor with `sh /data/librestation/init/supervise.sh --stop /run/librestation/hassd.pid` and remove the identity file. Pairing again generates a new identity. Remove the old entry in Home Assistant before adding its replacement.

## Station API

The Unix socket is restricted to the service owner. Use `lsctl hassd` with the following methods.

| Method | Parameters | Result |
| --- | --- | --- |
| `hass.status` | none | `connected` reports an authenticated session |
| `hass.list` | optional `domain`, `platform`, `area`, `query`, `offset`, `station_area` | `total`, `entities`, optional `next_offset`, `station_area_id` |
| `hass.control` | `entity_ids`, `action`, optional `data`, `station_area_id` | `accepted` and current states after the service returns |

```sh
lsctl hassd hass.list '{"platform":"matter","domain":"light"}'
lsctl hassd hass.control '{"entity_ids":["light.desk"],"action":"turn_on","data":{"brightness_pct":45}}'
```

LLMD must discover every target during the current delegation. Home Assistant checks exposure, entity availability and the action allowlist again at execution. A successful service call can precede physical completion. A lost response means the outcome is unknown. Never automatically replay writes.

### Lights in the speaker's room

The Decisions route for a bare room-light command uses `hass.list {"domain":"light","station_area":true}`. Component 0.3.0 resolves the device associated with this connection's config entry in Home Assistant. Only `offset` can accompany this filter. Every page includes the device's `station_area_id`, and each matching entity includes its effective `area_id`. An unassigned station yields a null id and an empty page. Older components reject the filter. LLMD asks for the room in either case. For an explicit room LLMD reads all lights and compares the area names and aliases itself.

The bridge handles up to eight requests at once and refuses the rest with `Home Assistant busy`.

The scoped `hass.control` includes the discovered `station_area_id` and the complete list of light ids. Home Assistant rechecks the room and the set of exposed lights before dispatch. The speaker's own entities stay excluded. This extension uses the existing v1 transport and requires no new pairing.

### Room temperature and humidity on the speaker display

Assign a room air sensor, thermostat or humidifier to an area in Home Assistant and expose it to Assist. Check that the speaker can see it with `lsctl hassd hass.list '{"domain":"sensor"}'`, using the corresponding domain for `climate` or `humidifier`. Ask «Какая температура и влажность в спальне?» or follow up with «А на кухне?».

For each request, `llmd` reads a temperature sensor's numeric `state` or a thermostat's `current_temperature`. The bridge reports the thermostat target separately as `temperature`. Explicit °F and K readings are converted to °C. When HA omits the unit on a temperature entity, the speaker assumes °C. The local `hass_list` tool adds `measured_celsius` rounded to tenths for the voice response. The wire protocol is unchanged.

For relative humidity, the speaker uses the numeric state of a `sensor` with `device_class: humidity` or the `current_humidity` attribute of a thermostat or humidifier. The `humidity` attribute is the target setting. The tool rounds measurements in the range 0–100% to whole percentages in `measured_humidity_pct`. A percent unit alone is ambiguous because batteries and soil moisture sensors also use it.

With `weather_display` enabled, the speaker shows the measurements as they are spoken, switching between degrees and percent in a combined answer. Only values present in both the current lookup and the answer qualify. Unavailable readings and control confirmations leave the display alone. Each new request needs a fresh lookup.

## Wire protocol v1

The pairing code is a base64 SHA-256 certificate fingerprint, a dot and a base64 token. The HA client pins the certificate before sending `{"type":"auth","token":"…"}`. The server responds with `{"type":"hello","version":1}`. A probe sets `probe:true` and exits after authentication.

- The station sends `{"type":"state","data":{…}}` on connect and on changes. A snapshot contains `volume`, `media`, `dnd`, `ambient`, `ring_music`, `mic`, `assistant` and `alarms`. A missing or null field means its source is unavailable. The assistant field contains only the session state. The `alarms` snapshot comes from `alarm.list` and includes the schedule, next Unix timestamp in milliseconds (`next_alarm_ms`) and ringing alarm IDs (`ringing`).
- Either side can send `{"type":"request","id":1,"method":"…","params":{…}}`. Each direction allocates its own IDs. Responses use `{"type":"result","id":1,"result":…}` or an `error` string.
- Only `volume.set`, `volume.mute`, `media.command` (transport), `dnd.set`, `ambient.set` and `ring.music` reach the local daemons. The other direction carries only `hass.list` and `hass.control`.

### Top LED ring

`ring.music` accepts a `style` of `auto`, `ball`, `blink`, `disco`, `polar` or `off`. The bridge acknowledges success with `{"ok":true}`. Read the mode and effective preset from the `ring_music` snapshot, for example `{"style":"auto","effect":"ball","playing":true}`. The bridge reads `ring.music.get` on connect and forwards `ring.music.changed` updates when any of these fields changes. The `playing` flag describes playback even when DND suppresses the LEDs.

Entering `auto` starts with `ball`. Forward track changes cycle through `ball → blink → disco → polar → ball`, and previous goes in reverse. Pause, resume and reselecting `auto` preserve the effect. Fixed effects still react to audio. The `off` style disables only the ring's music visuals.

On the station, `maind` saves the chosen style in `display.music_ring_state_file` before acknowledging the command. A restart restores that style, with `auto` starting at `ball`. If the file is absent or unreadable, `display.music_ring` supplies the default. Omitting the state file setting keeps changes in memory only.
