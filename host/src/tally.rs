//! What the statistics say, if somebody has agreed to them (java/tinydroid/Stats.java, docs/privacy.md): the most memory that Tinydroid has had, how many pictures there were a second
//! while something moved, and how often an app or Tinydroid itself has crashed. Not which app that was. The numbers wait in a small file until the home screen sends them. Whoever has
//! not agreed has no such file.
use crate::{disk, os, Machine};
use std::sync::{atomic::{AtomicBool, AtomicU32, Ordering::Relaxed}, OnceLock};

/// PostHog has the project there
const TO: &str = "https://us.i.posthog.com";
static OFF: AtomicBool = AtomicBool::new(false);
static CRASHES: AtomicU32 = AtomicU32::new(0);
static DATA: OnceLock<String> = OnceLock::new();

/// --no-stats: nothing is asked, counted or sent.
pub fn off() { OFF.store(true, Relaxed); }
pub fn crashed() { CRASHES.fetch_add(1, Relaxed); }
/// For the home screen: where to, the key for it, the version and the system. Only the packages of this project are built with a key (.github/workflows/release.yml), so a Tinydroid that
/// somebody has built for himself neither asks nor sends.
pub fn begin(data: &str) -> Option<String> {
    if OFF.load(Relaxed) { return None; }
    let key = option_env!("TINYDROID_STATS").map(String::from);
    // tests have a server of their own: "https://10.0.2.2:1234 key"
    #[cfg(feature = "trace")]
    let key = std::env::var("TINYDROID_STATS").ok().or(key);
    let key = key.filter(|k| !k.is_empty())?;
    let _ = DATA.set(data.into());
    Some(format!("{}{key} {} {}", if key.contains(' ') { String::new() } else { format!("{TO} ") }, env!("CARGO_PKG_VERSION"), if cfg!(windows) { "windows" } else { "linux" }))
}
/// A process ends, and what the device has written is on the disk: its numbers go to those of the processes before.
pub fn keep(m: &Machine) {
    let Some(d) = DATA.get() else { return };
    if !disk::text(format!("{d}/data/system/prefs")).is_ok_and(|s| s.lines().any(|l| l.starts_with("stats=") && l != "stats=0")) { return; }
    let f = format!("{d}/data/system/tally");
    let was = std::fs::read_to_string(&f).unwrap_or_default();
    let mut n = was.split(' ').map(|v| v.trim().parse::<u64>().unwrap_or(0)).chain([0; 4]);
    let mut was = || n.next().unwrap_or(0);
    let (kb, pictures, ns, crashes, now) = (was(), was(), was(), was(), m.vm.ext.fw.pulse.smooth);
    let _ = std::fs::write(&f, format!("{} {} {} {}", kb.max(os::most()), pictures + now.pictures, ns + now.ns, crashes + CRASHES.load(Relaxed) as u64));
}
