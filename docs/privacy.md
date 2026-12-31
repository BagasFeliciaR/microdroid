# Privacy

Tinydroid has no account and no ads. Apps and their data are in the folder `storage` on your computer.

## Statistics

The packages from [Releases](https://github.com/zhinea/tinydroid/releases) ask once, on the home screen, whether they may send statistics. Nothing is sent before you agree, and closing the question means no. If you agree, they send one message a day, after you have used an app. It says:

- a random ID, which is made when you agree and deleted when you turn statistics off
- the version of Tinydroid, and whether it runs on Windows or Linux
- the most RAM it used, in MB
- the frames per second while something on the screen was moving
- how many times an app or Tinydroid crashed

It does not contain the names of apps, accounts or files, or anything that you type or see. This is a whole message:

    {"created_at": "2026-12-29T07:00:00.123Z", "batch": [{
      "event": "day", "uuid": "(number of this message)", "distinct_id": "(the random ID)", "timestamp": "2026-12-29T07:00:00.123Z",
      "options": {"process_person_profile": false},
      "properties": {"version": "0.11.5", "system": "windows", "ram_mb": 61, "fps": 58, "crashes": 0, "$ip": "0.0.0.0", "$geoip_disable": true}}]}

The messages go to [PostHog](https://posthog.com), a service for statistics, on servers in the USA. Like every server that you connect to, theirs sees the IP address of your computer. PostHog stores the address that a message names, and ours names 0.0.0.0. It also asks PostHog not to look up a place for it.

To turn statistics on or off, open Settings on the home screen. With `--no-stats`, Tinydroid does not ask and does not send anything in that run. If you build Tinydroid yourself, it has no key for PostHog, so it never asks or sends.

The code for this is in [Stats.java](../java/tinydroid/Stats.java) and [tally.rs](../host/src/tally.rs).

## Apps

Apps that you install use the network as they would on a phone. What they send is up to them.
