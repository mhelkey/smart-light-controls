# smart-light-controls

A small Rust web server for controlling WiZ smart lights on the local network. It talks
to the bulbs directly (JSON over UDP port 38899), with no cloud or account.

Bulbs are found by broadcast and identified by MAC address, so they don't need static
IPs, and new bulbs show up on their own once they have joined the Wi-Fi.

Schedules run on the server, so no browser needs to be open. Each one has a time, days
(or just once), lights, and what to do: turn off, or turn on with a brightness and a
white, color or scene, optionally brightening gradually
and turning off again at a set time (the next day if that is earlier than the start). A fade stops if someone changes
the brightness or switches the light off, and does not resume if the server restarts.

Commands to a bulb are tried 4 times, 0.4 s apart. Schedules also retry bulbs that don't
answer every 20 s, 6 times in all.

## Run

    cargo run            # http://localhost:8090
    cargo test

| Variable        | Default           |                                        |
| --------------- | ----------------- | -------------------------------------- |
| `LISTEN`        | `0.0.0.0:8090`    | Address of the web server              |
| `WIZ_BROADCAST` | `255.255.255.255` | Broadcast address used to find bulbs   |
| `STATE_FILE`    | `state.json`      | Where names and schedules are saved    |
| `TZ`            | system time zone  | Time zone for schedules                |

The systemd unit sets `TZ=America/Los_Angeles` and keeps its state in
`/var/lib/smart-light-controls/`. The last known bulb addresses are saved beside it in
`bulbs.json`, which is safe to delete.

## Deploy to the Pi

    SSH_KEY=~/.ssh/id_rsa deploy/deploy.sh user@pi

This builds on the Pi (which needs Rust) and installs a systemd service.
Logs: `journalctl -u smart-light-controls`.

## API

    GET  /api/lights
    POST /api/lights   {"macs": ["aabbccddeeff"], "set": {"state": true, "dimming": 50}}
    PUT  /api/names    {"mac": "aabbccddeeff", "name": "Desk"}
    GET  /api/schedules
    PUT  /api/schedules       {"id": 0, "name": "Wake up", "enabled": true, "time": "06:30", "days": [1,2,3,4,5],
                               "macs": null, "set": {"state": true, "dimming": 80, "temp": 2700},
                               "fade_minutes": 30, "off_time": "08:00"}
    DELETE /api/schedules/1
    POST /api/schedules/test  (same body as PUT) tries it now, then restores the lights

Leave out `macs` to change every light. Settings: `state`, `dimming` (10-100),
`temp` (2200-6500), `r`/`g`/`b` (0-255), `sceneId` (1-32). For schedules, id 0 creates a new one,
days count from Sunday = 0 (empty means once), and `macs: null` means every light.

## Security

- There is no login: anyone on the LAN or your tailnet can use the page. The bulbs' own
  protocol has no authentication either.
- The systemd unit only allows traffic to and from `192.168.4.0/22` (the LAN) and
  `100.64.0.0/10` (Tailscale IPv4), so the page is not reachable from the internet. Open it
  at `http://<the Pi's Tailscale IP>:8090`. Update the unit if the LAN range changes.
- Requests with a non-local `Host`, or without a JSON content type, are refused so other
  websites can't control the lights through a visitor's browser.
- Keep the bulbs themselves off the internet at the router. "Allow local communication"
  must stay on in the WiZ app.
- A bulb paused on an eero router stopped answering broadcasts (and at times ARP), so it
  is found only at its last known address. `smart-light-neighbors` keeps that address usable.
  If a bulb gets a new IP and doesn't show up, resume it for a minute.
