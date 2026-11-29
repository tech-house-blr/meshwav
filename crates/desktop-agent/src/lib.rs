//! The sending side: capture system audio, encode Opus or lossless PCM, send AEAD-sealed UDP to the active paired
//! receiver (several can be connected; see `meshwav use`). The receiver keeps the session alive with
//! sealed `Punch` packets about once a second; the agent stops sending after `PEER_TIMEOUT`.
//!
//!   meshwav send [--pair] [--bind IP:PORT] [--identity PATH] [--authorized PATH] [--source SINK.monitor] [--no-redirect] [--kbps 160] [--frame-ms 10] [--codec opus|lossless] [--config PATH] [--log-level LEVEL]
//!
//! Redirect (default): while a receiver is connected, the default output becomes a virtual "Meshwav"
//! sink and every stream is moved onto it, so the PC plays nothing locally. The previous output is
//! restored 15 s after the receiver goes away and on exit. `--no-redirect` or `--source` turn it off.
//!
//! Pairing: `meshwav pair` (against the running agent), `--pair` or typing `pair` on stdin opens a 2-minute window with a 6-digit code.
//! Defaults: bind = <tailscale ipv4>:47900, identity = ~/.config/meshwav/identity and paired
//! devices = ~/.config/meshwav/authorized_peers (both 0600, created on first use). The listener
//! refuses non-tailnet addresses. Capture uses `parec` (PulseAudio or
//! PipeWire-pulse) on the default sink's monitor.
#[macro_use]
mod log;
mod config;
#[cfg(windows)]
mod capture_windows;
#[cfg(windows)]
mod process_loopback_windows;
mod control;
mod fleet;
mod invite;
mod redirect;
#[cfg(windows)]
mod duck_windows;

#[cfg(not(windows))]
type Redirector = redirect::Redirect<redirect::Pactl>;
#[cfg(windows)]
type Redirector = duck_windows::Duck;
mod store;

use audio_codec::opus::OpusEncoder;
use audio_protocol::crypto::{Direction, Opener, Sealer};
use audio_protocol::handshake::{self, hex};
use audio_protocol::control::{Message, CODEC_KEEP, CODEC_OPUS, CODEC_PCM, FRAME_CHOICES_MS, MAX_KBPS, MIN_KBPS, PCM_FRAME_BYTES, REJECT_BITRATE, REJECT_CODEC, REJECT_ENCODER, REJECT_FRAME};
use audio_protocol::packet::{frame_flags, Header, PacketType, FLAG_PCM};
use audio_protocol::server::{Outcome, Server};
use audio_transport::is_tailnet_or_loopback;
use std::io::{BufRead, Read};
use std::net::{SocketAddr, UdpSocket};
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

static STOP: AtomicBool = AtomicBool::new(false);
/// Set when the receiver says goodbye, so the redirect is undone right away instead of after the grace period.
static BYE: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

/// Where the sender keeps its settings, keys and control file: `~/.config/meshwav`, or
/// `%APPDATA%\meshwav` on Windows.
fn config_dir() -> std::path::PathBuf {
    #[cfg(windows)]
    {
        std::path::PathBuf::from(std::env::var_os("APPDATA").expect("APPDATA")).join("meshwav")
    }
    #[cfg(not(windows))]
    {
        std::path::PathBuf::from(std::env::var("HOME").expect("HOME")).join(".config/meshwav")
    }
}

/// Make Ctrl-C (and SIGTERM on Unix) set STOP so the agent shuts down cleanly.
fn install_stop_handlers() {
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as usize);
        libc::signal(libc::SIGTERM, on_signal as *const () as usize);
    }
    #[cfg(windows)]
    {
        let _ = ctrlc::set_handler(|| STOP.store(true, Ordering::SeqCst));
    }
}

/// Restores the audio output when main unwinds or returns (not on `process::exit`).
struct RedirectGuard(Arc<Mutex<Redirector>>);

impl Drop for RedirectGuard {
    fn drop(&mut self) {
        if let Ok(mut r) = self.0.lock() {
            r.shutdown();
        }
    }
}

const STREAM_ID: u32 = 1;
/// Keepalives use their own stream id (own nonce/seq space) so audio sequence numbers stay gap-free.
const CONTROL_STREAM: u32 = 2;
const KEEPALIVE: Duration = Duration::from_secs(1);
const PEER_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_PORT: u16 = 47900;
/// How often the active receiver is told which agent-clock time a frame was captured at.
const TIMEREF_EVERY: Duration = Duration::from_millis(500);

/// Agent clock for latency measurement: microseconds since the first call (monotonic, so it never jumps).
fn clock_us() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64
}

/// One connected receiver. A new successful handshake from the same device replaces its session.
/// Volume requests from one receiver closer together than this are dropped (a slider drag sends many).
const VOLUME_MIN_GAP: Duration = Duration::from_millis(30);
/// Most sealed control messages one receiver may send per second. Normal use is a few per second
/// (pings, level reports, volume at 33/s while dragging); a flood beyond this is dropped unread.
const CONTROL_PER_SEC: u32 = 200;
/// A receiver can ask for the audio or retune the encoder at most this often. Both do real work
/// (a disk write, an encoder rebuild), and a person cannot usefully do either faster.
const PLAY_HERE_MIN_GAP: Duration = Duration::from_secs(1);
const SET_CONFIG_MIN_GAP: Duration = Duration::from_millis(250);

/// Fixed one-second window counter.
struct Budget {
    window: Option<Instant>,
    used: u32,
}

impl Budget {
    fn new() -> Self {
        Self { window: None, used: 0 }
    }
    fn allow(&mut self, now: Instant, limit: u32) -> bool {
        if self.window.is_none_or(|w| now.saturating_duration_since(w) >= Duration::from_secs(1)) {
            self.window = Some(now);
            self.used = 0;
        }
        self.used += 1;
        self.used <= limit
    }
}

struct Session {
    addr: SocketAddr,
    peer: [u8; 32],
    name: String,
    connected_at: Instant,
    /// Last active/standby state announced to the receiver (`None` = not told yet).
    told: Option<bool>,
    last_seen: Instant,
    sealer: Sealer,
    /// Agent-to-receiver packets on the control stream: keepalives and control replies.
    keepalive: Sealer,
    opener: Opener,
    /// Receiver-to-agent control packets (own stream id, own nonce space).
    ctl_opener: Opener,
    ctl: ControlState,
    /// The receiver said goodbye: ignore its packets until a new handshake replaces this session.
    closed: bool,
    /// Output level this receiver last reported while it was active (`None` = it cannot report one).
    level: Option<u8>,
    /// When a volume request from this receiver was last forwarded (rate limit).
    vol_fwd_at: Option<Instant>,
    /// Rate limits for this receiver's control messages.
    ctl_budget: Budget,
    play_here_at: Option<Instant>,
    set_config_at: Option<Instant>,
}

/// Runtime configuration requests from the receiver. Pure state, so the policy is unit-testable.
#[derive(Default)]
struct ControlState {
    /// Accepted request waiting for the capture loop to apply it at the next frame boundary.
    pending: Option<(u16, u32, u8, u8)>,
    last_req: Option<u16>,
    last_reply: Option<Message>,
}

impl ControlState {
    /// Handle a decoded receiver message. Returns a reply to send right away, if any.
    /// A repeated request id is answered with the stored reply and never applied twice.
    fn on_message(&mut self, msg: Message) -> Option<Message> {
        let Message::SetConfig { req, kbps, frame_ms, codec } = msg else { return None };
        if self.last_req == Some(req) {
            return self.last_reply.clone(); // still pending: stay silent, the receiver will retry
        }
        self.last_req = Some(req);
        self.last_reply = None;
        self.pending = None;
        let reject = |reason| Some(Message::ConfigRejected { req, reason });
        let reply = if kbps != 0 && !(MIN_KBPS..=MAX_KBPS).contains(&kbps) {
            reject(REJECT_BITRATE)
        } else if frame_ms != 0 && !FRAME_CHOICES_MS.contains(&frame_ms) {
            reject(REJECT_FRAME)
        } else if ![CODEC_KEEP, CODEC_OPUS, CODEC_PCM].contains(&codec) {
            reject(REJECT_CODEC)
        } else {
            self.pending = Some((req, kbps, frame_ms, codec));
            None
        };
        self.last_reply = reply.clone();
        reply
    }

    /// Called by the capture loop between frames. `apply` switches the encoder and returns the values
    /// now in force, or an error reason. Returns the reply to send.
    fn take_pending(&mut self, apply: impl FnOnce(u32, u8, u8) -> Result<(u32, u8, u8), u8>) -> Option<Message> {
        let (req, kbps, frame_ms, codec) = self.pending.take()?;
        let reply = match apply(kbps, frame_ms, codec) {
            Ok((kbps, frame_ms, codec)) => Message::ConfigApplied { req, kbps, frame_ms, codec },
            Err(reason) => Message::ConfigRejected { req, reason },
        };
        self.last_reply = Some(reply.clone());
        Some(reply)
    }
}

/// Every connected receiver and which one is active (gets audio). The others stay on keepalives.
struct Fleet {
    sessions: Vec<Session>,
    preferred: Option<fleet::Key>,
    active: Option<fleet::Key>,
    preferred_path: std::path::PathBuf,
}

impl Fleet {
    fn online_keys(&self) -> Vec<fleet::Key> {
        let mut v: Vec<&Session> = self.sessions.iter().filter(|s| s.online()).collect();
        v.sort_by_key(|s| s.connected_at);
        v.iter().map(|s| s.peer).collect()
    }

    /// Tell every receiver that is connected that this sender is stopping.
    fn tell_stopped(&mut self, sock: &UdpSocket) {
        for s in self.sessions.iter_mut().filter(|s| s.online() && !s.closed) {
            s.send_control(&Message::SenderStopped, sock);
        }
    }

    fn any_online(&self) -> bool {
        self.sessions.iter().any(Session::online)
    }

    fn is_online(&self, key: &fleet::Key) -> bool {
        self.sessions.iter().any(|s| &s.peer == key && s.online())
    }

    fn active_session(&mut self) -> Option<&mut Session> {
        let a = self.active?;
        self.sessions.iter_mut().find(|s| s.peer == a && s.online())
    }

    /// Re-run the selection and tell receivers whose state changed. Cheap; called every frame.
    fn update(&mut self, sock: &UdpSocket) {
        self.sessions.retain(|s| s.last_seen.elapsed() < Duration::from_secs(60));
        let new = fleet::choose(self.preferred, self.active, &self.online_keys());
        if new != self.active {
            let label = |k: Option<fleet::Key>| match k.and_then(|k| self.sessions.iter().find(|s| s.peer == k)) {
                Some(s) => format!("'{}'", s.name),
                None => "nobody".to_string(),
            };
            info!("active receiver: {} (was {})", label(new), label(self.active));
            self.active = new;
        }
        let active = self.active;
        for s in self.sessions.iter_mut().filter(|s| s.online()) {
            let want = Some(s.peer) == active;
            if s.told != Some(want) {
                s.send_control(&Message::ActiveState { active: want }, sock);
                s.told = Some(want);
            }
        }
    }

    /// Once a second: keepalives for everyone, and the active/standby state again (a lost packet only delays it).
    fn keepalive(&mut self, sock: &UdpSocket) {
        self.update(sock);
        let active = self.active;
        // What the playing receiver last reported, so the others can show and change it.
        let level = self.sessions.iter().find(|s| Some(s.peer) == active && s.online()).and_then(|s| s.level);
        for s in self.sessions.iter_mut().filter(|s| s.online()) {
            s.send_keepalive(sock);
            if let (Some(percent), false) = (level, Some(s.peer) == active) {
                s.send_control(&Message::VolumeLevel { percent }, sock);
            }
            s.send_control(&Message::ActiveState { active: Some(s.peer) == active }, sock);
            s.send_control(&Message::PlayHereSupported, sock);
        }
    }
}

impl Session {
    fn online(&self) -> bool {
        self.last_seen.elapsed() < PEER_TIMEOUT
    }

    /// Sealed empty `Punch` on the control stream: proves liveness (and the handshake) to the receiver.
    fn send_control(&mut self, msg: &Message, sock: &UdpSocket) {
        let h = Header { ptype: PacketType::Control, stream_id: 0, seq: 0, timestamp: 0, frag_idx: 0, frag_cnt: 1, flags: 0 };
        let mut out = Vec::with_capacity(96);
        if self.keepalive.seal(h, &msg.encode(), &mut out).is_ok() {
            let _ = sock.send_to(&out, self.addr);
        }
    }

    fn send_keepalive(&mut self, sock: &UdpSocket) {
        let h = Header {
            ptype: PacketType::Punch,
            stream_id: 0,
            seq: 0,
            timestamp: 0,
            frag_idx: 0,
            frag_cnt: 1,
            flags: 0,
        };
        let mut out = Vec::with_capacity(64);
        if self.keepalive.seal(h, &[], &mut out).is_ok() {
            let _ = sock.send_to(&out, self.addr);
        }
    }
}

/// This computer's name, sent to receivers so they can show it instead of an address.
fn computer_name() -> String {
    let env = |k: &str| std::env::var(k).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    env("COMPUTERNAME")
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
        .or_else(|| env("HOSTNAME"))
        .unwrap_or_default()
}

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1).cloned())
}

/// Random 6-digit pairing code (uniform, rejection sampled).
fn new_code() -> String {
    loop {
        let mut b = [0u8; 4];
        getrandom::getrandom(&mut b).expect("random");
        let v = u32::from_le_bytes(b);
        if v < 4_000_000_000 {
            return format!("{:06}", v % 1_000_000);
        }
    }
}

fn pairing_text(addr: SocketAddr, public: &[u8; 32], code: &str) -> String {
    format!(
        "pairing code {code} (valid 2 minutes, one use)\nkey fingerprint {}  (a receiver finding this sender by code alone asks you to confirm it)\npair: meshwav://pair?host={}&port={}&pk={}&code={code}\nor enter in the app: host={} port={} pk={} code={code}",
        audio_protocol::handshake::fingerprint(public),
        addr.ip(),
        addr.port(),
        hex(public),
        addr.ip(),
        addr.port(),
        hex(public)
    )
}

fn fatal(msg: &str) -> ! {
    eprintln!("meshwav-agent: {msg}");
    std::process::exit(2);
}

/// The settings file: `--config PATH` (must exist), else `config.toml` in the config dir (optional).
fn load_config(args: &[String], cfg_dir: &std::path::Path) -> config::Config {
    let (path, required) = match arg(args, "--config") {
        Some(p) => (std::path::PathBuf::from(p), true),
        None => (cfg_dir.join("config.toml"), false),
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => config::Config::parse(&text).unwrap_or_else(|e| fatal(&format!("{}: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !required => config::Config::default(),
        Err(e) => fatal(&format!("cannot read {}: {e}", path.display())),
    }
}

/// Start reading 48 kHz stereo s16le from `source`: a `parec` child on Linux, WASAPI loopback on Windows.
#[cfg(not(windows))]
fn open_capture(source: &str) -> (Box<dyn Read + Send>, Option<std::process::Child>) {
    let mut child = Command::new("parec")
        .args(["-d", source, "--format=s16le", "--rate=48000", "--channels=2", "--raw", "--latency-msec=10"])
        .stdout(Stdio::piped())
        .spawn()
        .expect("failed to start parec (is PulseAudio/PipeWire-pulse installed?)");
    let stdout = child.stdout.take().unwrap();
    (Box::new(stdout), Some(child))
}

#[cfg(windows)]
fn open_capture(_source: &str) -> (Box<dyn Read + Send>, Option<std::process::Child>) {
    match capture_windows::Loopback::start() {
        Ok(l) => (Box::new(l), None),
        Err(e) => fatal(&format!("cannot capture the system audio: {e}")),
    }
}

/// The tailnet address. On Windows the sender starts at sign-in, often before Tailscale is up and
/// with nothing to restart it (Linux's systemd retries every 5 s), so it waits up to two minutes.
fn tailscale_ip_waiting() -> Option<String> {
    #[cfg(windows)]
    for n in 0..40 {
        if let Some(ip) = tailscale_ip() {
            if n > 0 {
                info!("tailscale is up after {} s", n * 3);
            }
            return Some(ip);
        }
        if n == 0 {
            info!("tailscale has no address yet; waiting for it (up to 2 min)");
        }
        std::thread::sleep(Duration::from_secs(3));
    }
    tailscale_ip()
}

fn tailscale_ip() -> Option<String> {
    let mut c = Command::new("tailscale");
    c.args(["ip", "-4"]);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut c, 0x0800_0000); // no console window flashing up
    let out = c.output().ok()?;
    String::from_utf8(out.stdout)
        .ok()?
        .lines()
        .next()
        .map(|s| s.trim().to_string())
}

/// Monitors of every sink that currently carries a real, uncorked stream (system chatter ignored).
/// The capture follows these live; `--source NAME` pins one instead.
fn active_sources() -> Vec<String> {
    let mut found = Vec::new();
    let list = |what: &str| -> Vec<Vec<String>> {
        Command::new("pactl")
            .args(["list", "short", what])
            .output()
            .ok()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .map(|l| l.split('\t').map(str::to_string).collect())
                    .collect()
            })
            .unwrap_or_default()
    };
    let sinks = list("sinks");
    // Long form so system chatter (speech-dispatcher) can be ignored; first real stream wins.
    let long = Command::new("pactl")
        .args(["list", "sink-inputs"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    for block in long.split("Sink Input #").skip(1) {
        if block.contains("speech-dispatcher") || block.contains("Corked: yes") {
            continue;
        }
        let id = block
            .lines()
            .find_map(|l| l.trim().strip_prefix("Sink: "))
            .map(str::trim);
        if let Some(name) = id
            .and_then(|id| {
                sinks
                    .iter()
                    .find(|s| s.first().map(String::as_str) == Some(id))
            })
            .and_then(|s| s.get(1))
        {
            let m = format!("{name}.monitor");
            if !found.contains(&m) {
                found.push(m);
            }
        }
    }
    found
}

/// Run one local control command (`devices`, `use`, `rename`, `remove`) and return the reply text.
/// Requests are tab-separated lines: `devices`, `use\t<device|auto>`, `rename\t<device>\t<new name>`.
fn run_command(
    line: &str,
    server: &Mutex<Server>,
    fleet: &Mutex<Fleet>,
    sock: &UdpSocket,
    authorized_path: &std::path::Path,
) -> String {
    let parts: Vec<&str> = line.trim_end_matches(['\r', '\n']).split('\t').collect();
    let list: Vec<(fleet::Key, String)> = server.lock().unwrap().authorized().iter().map(|a| (a.public, a.name.clone())).collect();
    let find = |q: &str| match fleet::resolve(q, &list) {
        fleet::Resolved::One(i) => Ok(i),
        fleet::Resolved::None => Err(format!("error: no paired device matches '{q}' (try `devices`)")),
        fleet::Resolved::Ambiguous => Err(format!("error: '{q}' matches more than one device; use more of the name or the key")),
    };
    match parts.as_slice() {
        ["devices"] => {
            let mut f = fleet.lock().unwrap();
            f.update(sock);
            if list.is_empty() {
                return "no paired devices yet".to_string();
            }
            let mut out = String::new();
            for (key, name) in &list {
                let state = if f.active == Some(*key) {
                    "active"
                } else if f.is_online(key) {
                    "standby"
                } else {
                    "offline"
                };
                let pref = if f.preferred == Some(*key) { "  (chosen)" } else { "" };
                out.push_str(&format!("{:<20} {}  {state}{pref}\n", name, &hex(key)[..16]));
            }
            out.trim_end().to_string()
        }
        ["use", q] if q.trim().eq_ignore_ascii_case("auto") => {
            let mut f = fleet.lock().unwrap();
            f.preferred = None;
            if let Err(e) = store::save_preferred(&f.preferred_path, None) {
                return format!("error: could not save the choice: {e}");
            }
            f.update(sock);
            "automatic selection: the device that was connected first keeps the audio".to_string()
        }
        ["use", q] => {
            let (key, name) = match find(q) {
                Ok(i) => list[i].clone(),
                Err(e) => return e,
            };
            let mut f = fleet.lock().unwrap();
            if let Err(e) = store::save_preferred(&f.preferred_path, Some(&key)) {
                return format!("error: could not save the choice: {e}");
            }
            f.preferred = Some(key);
            f.update(sock);
            if f.is_online(&key) {
                format!("audio now goes to '{name}'")
            } else {
                format!("'{name}' is offline; it gets the audio as soon as it connects")
            }
        }
        ["rename", q, new] => {
            let new: String = new.chars().filter(|c| !c.is_control()).collect::<String>().trim().to_string();
            if new.is_empty() {
                return "error: the new name is empty".to_string();
            }
            let (key, _) = match find(q) {
                Ok(i) => list[i].clone(),
                Err(e) => return e,
            };
            let snapshot = {
                let mut srv = server.lock().unwrap();
                srv.rename(&key, &new);
                srv.authorized().to_vec()
            };
            if let Err(e) = store::save_authorized(authorized_path, &snapshot) {
                return format!("error: could not save paired devices: {e}");
            }
            if let Some(s) = fleet.lock().unwrap().sessions.iter_mut().find(|s| s.peer == key) {
                s.name = new.clone();
            }
            format!("renamed to '{new}'")
        }
        ["remove", q] => {
            let (key, name) = match find(q) {
                Ok(i) => list[i].clone(),
                Err(e) => return e,
            };
            let snapshot = {
                let mut srv = server.lock().unwrap();
                srv.revoke(&key);
                srv.authorized().to_vec()
            };
            if let Err(e) = store::save_authorized(authorized_path, &snapshot) {
                return format!("error: could not save paired devices: {e}");
            }
            let mut f = fleet.lock().unwrap();
            f.sessions.retain(|s| s.peer != key);
            if f.preferred == Some(key) {
                f.preferred = None;
                if let Err(e) = store::save_preferred(&f.preferred_path, None) {
                    return format!("removed '{name}', but could not clear the saved choice: {e}");
                }
            }
            f.update(sock);
            format!("removed '{name}'; it must pair again with a new code to connect")
        }
        _ => "error: commands are `devices`, `use <device|auto>`, `rename <device> <new name>`, `remove <device>`".to_string(),
    }
}

/// `meshwav devices | use <device|auto> | rename <device> <new name>`: talk to the running agent.
fn client(args: &[String], sock_path: &std::path::Path) -> ! {
    let mut words: Vec<&str> = Vec::new();
    let mut it = args.iter().skip(1);
    while let Some(a) = it.next() {
        if a == "--control" {
            it.next();
        } else if !a.starts_with("--") {
            words.push(a);
        }
    }
    let line = match words.as_slice() {
        ["devices"] => "devices".to_string(),
        ["pair"] => "pair".to_string(),
        ["use", rest @ ..] if !rest.is_empty() => format!("use\t{}", rest.join(" ")),
        ["rename", dev, rest @ ..] if !rest.is_empty() => format!("rename\t{dev}\t{}", rest.join(" ")),
        ["remove", rest @ ..] if !rest.is_empty() => format!("remove\t{}", rest.join(" ")),
        _ => {
            eprintln!("usage: meshwav devices | pair | use <device|auto> | rename <device> <new name> | remove <device>");
            std::process::exit(2);
        }
    };
    let mut c = control::connect(sock_path).unwrap_or_else(|e| {
        eprintln!("cannot reach the running agent at {} ({e}); is it started?", sock_path.display());
        std::process::exit(1);
    });
    let _ = c.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = writeln!(c, "{line}");
    let mut reply = String::new();
    let _ = std::io::BufReader::new(c).read_to_string(&mut reply);
    println!("{}", reply.trim_end());
    std::process::exit(if reply.starts_with("error") { 1 } else { 0 });
}

/// Entry point shared by `meshwav send` and the `meshwav-agent` compatibility command. `args[0]` is the program name.
pub fn run(args: Vec<String>) {
    let cfg_dir = config_dir();
    let control_path = arg(&args, "--control").map(std::path::PathBuf::from).unwrap_or_else(|| cfg_dir.join("control.sock"));
    if matches!(args.get(1).map(String::as_str), Some("devices" | "use" | "rename" | "remove" | "pair")) {
        client(&args, &control_path);
    }
    let cfg = load_config(&args, &cfg_dir);
    let origin = |flag: &str, key: &str| if arg(&args, flag).is_some() { flag.to_string() } else { format!("config.toml `{key}`") };
    let setting = |flag: &str, key: &str| arg(&args, flag).or_else(|| cfg.get(key).map(String::from));
    let number = |flag: &str, key: &str, default: u32| match setting(flag, key) {
        None => default,
        Some(v) => v.parse().unwrap_or_else(|_| fatal(&format!("{}: `{v}` is not a number", origin(flag, key)))),
    };
    let kbps = number("--kbps", "kbps", 160);
    let frame_ms = number("--frame-ms", "frame_ms", 10);
    // What is sent until a receiver asks for something else.
    let start_codec = match setting("--codec", "codec").as_deref() {
        None | Some("opus") => CODEC_OPUS,
        Some("lossless") => CODEC_PCM,
        Some(v) => fatal(&format!("{}: `{v}` must be opus or lossless", origin("--codec", "codec"))),
    };
    if let Some(v) = setting("--log-level", "log_level") {
        log::set_level(log::parse_level(&v).unwrap_or_else(|| fatal(&format!("{}: `{v}` is not one of error, warn, info, debug", origin("--log-level", "log_level")))));
    }
    let source = setting("--source", "source");
    let no_redirect = args.iter().any(|a| a == "--no-redirect") || cfg.flag("no_redirect").unwrap_or_else(|e| fatal(&e)).unwrap_or(false);
    let bind = setting("--bind", "bind").unwrap_or_else(|| match tailscale_ip_waiting() {
        Some(ip) => format!("{ip}:{DEFAULT_PORT}"),
        None => {
            eprintln!("cannot determine tailscale IP; pass --bind IP:PORT");
            std::process::exit(2);
        }
    });
    let identity_path = arg(&args, "--identity").map(std::path::PathBuf::from).unwrap_or_else(|| cfg_dir.join("identity"));
    let authorized_path = arg(&args, "--authorized").map(std::path::PathBuf::from).unwrap_or_else(|| cfg_dir.join("authorized_peers"));
    if args.iter().any(|a| a == "--key-file") {
        eprintln!("--key-file is gone: devices now pair with a one-time code (run with --pair)");
        std::process::exit(2);
    }
    let identity = store::load_or_create_identity(&identity_path).unwrap_or_else(|e| {
        eprintln!("identity: {e}");
        std::process::exit(2);
    });
    let authorized = store::load_authorized(&authorized_path).unwrap_or_else(|e| {
        eprintln!("authorized peers: {e}");
        std::process::exit(2);
    });

    let addr: SocketAddr = bind.parse().expect("bad --bind");
    if !is_tailnet_or_loopback(addr.ip()) {
        eprintln!(
            "refusing to bind {}: not a tailnet or loopback address",
            addr.ip()
        );
        std::process::exit(2);
    }
    // Right after boot the tailnet address can be reported before the interface accepts it, so a failed
    // bind is retried for up to a minute instead of ending the process.
    let sock = {
        let mut tries = 0u32;
        loop {
            match UdpSocket::bind(addr) {
                Ok(s) => break s,
                Err(e) if tries < 30 => {
                    if tries == 0 {
                        info!("cannot bind {addr} yet ({e}); retrying for up to 1 min");
                    }
                    tries += 1;
                    std::thread::sleep(Duration::from_secs(2));
                }
                Err(e) => {
                    eprintln!("bind {addr} failed: {e}");
                    std::process::exit(2);
                }
            }
        }
    };
    info!("meshwav-agent listening on {addr}");
    info!("agent public key: {}", hex(&identity.public));
    info!("paired devices: {}", authorized.len());
    let t0 = Instant::now();
    let now_ms = move || t0.elapsed().as_millis() as u64;
    let public = identity.public;
    let mut srv = Server::new(identity, authorized);
    srv.set_name(&computer_name());
    let server = Arc::new(Mutex::new(srv));
    let open_window = {
        let server = server.clone();
        move || {
            let code = new_code();
            server.lock().unwrap().open_pairing(&code, now_ms());
            invite::announce(addr.ip(), public, addr.port(), Duration::from_millis(audio_protocol::server::PAIR_TTL_MS));
            pairing_text(addr, &public, &code)
        }
    };
    let pair_cmd = open_window.clone();
    if args.iter().any(|a| a == "--pair") {
        println!("{}", open_window());
    } else if server.lock().unwrap().authorized().is_empty() {
        info!("no paired devices yet: run `meshwav pair`");
    }
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            match line {
                Ok(l) if l.trim() == "pair" => println!("{}", open_window()),
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });

    let mut last_timeref = Instant::now();
    let mut enc = OpusEncoder::new(frame_ms * 1000, kbps, false).expect("encoder");
    let mut frame_samples = if start_codec == CODEC_PCM { PCM_FRAME_BYTES / 4 } else { enc.frame_samples() };
    let (mut cur_kbps, mut cur_frame_ms, mut cur_codec) = (kbps, frame_ms, start_codec);

    let preferred_path = cfg_dir.join("active_peer");
    let session: Arc<Mutex<Fleet>> = Arc::new(Mutex::new(Fleet {
        sessions: Vec::new(),
        preferred: store::load_preferred(&preferred_path),
        active: None,
        preferred_path,
    }));
    {
        let (sock, session, server) = (sock.try_clone().unwrap(), session.clone(), server.clone());
        let authorized_path = authorized_path.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            loop {
                let Ok((n, from)) = sock.recv_from(&mut buf) else {
                    // e.g. ICMP unreachable after a receiver vanished; never spin
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                };
                let d = &buf[..n];
                if handshake::is_handshake(d) {
                    let out = server.lock().unwrap().handle(from, d, now_ms());
                    match out {
                        Outcome::Reply(r) => {
                            let _ = sock.send_to(&r, from);
                        }
                        Outcome::Established { keys, peer, name, newly_paired } => {
                            if newly_paired {
                                let list = server.lock().unwrap().authorized().to_vec();
                                if let Err(e) = store::save_authorized(&authorized_path, &list) {
                                    warn!("could not save paired devices: {e}");
                                }
                            }
                            let mut cur = session.lock().unwrap();
                            // A device re-keying itself (network change, idle reconnect) is not news.
                            let old = cur.sessions.iter().position(|s| s.peer == peer);
                            let rekey = old.is_some_and(|i| cur.sessions[i].online());
                            if newly_paired || !rekey {
                                info!(
                                    "{} '{name}' (key {}) connected from {from}",
                                    if newly_paired { "paired new device" } else { "device" },
                                    &hex(&peer)[..16]
                                );
                            }
                            let connected_at = match old {
                                Some(i) if rekey => cur.sessions[i].connected_at,
                                _ => Instant::now(),
                            };
                            let mut s = Session {
                                addr: from,
                                peer,
                                name: name.clone(),
                                connected_at,
                                told: None,
                                last_seen: Instant::now(),
                                sealer: Sealer::new(&keys.to_receiver, Direction::AgentToReceiver, STREAM_ID, 0),
                                keepalive: Sealer::new(&keys.to_receiver, Direction::AgentToReceiver, CONTROL_STREAM, 0),
                                opener: Opener::new(&keys.to_agent, Direction::ReceiverToAgent, STREAM_ID),
                                ctl_opener: Opener::new(&keys.to_agent, Direction::ReceiverToAgent, CONTROL_STREAM),
                                ctl: ControlState::default(),
                                closed: false,
                                level: None,
                                vol_fwd_at: None,
                                ctl_budget: Budget::new(),
                                play_here_at: None,
                                set_config_at: None,
                            };
                            s.send_keepalive(&sock); // doubles as the receiver's pairing/handshake confirmation
                            cur.sessions.retain(|x| x.peer != peer);
                            cur.sessions.push(s);
                            cur.update(&sock);
                        }
                        Outcome::Rejected(why) => warn!("handshake from {from} rejected: {why}"),
                        Outcome::None => {}
                    }
                } else {
                    let mut f = session.lock().unwrap();
                    let active = f.active;
                    let Some(i) = f.sessions.iter().position(|s| s.addr == from) else { continue };
                    let is_active = Some(f.sessions[i].peer) == active;
                    let others_online = f.sessions.iter().enumerate().any(|(j, s)| j != i && s.online());
                    let mut play_here = None;
                    let mut set_volume = None;
                    let s = &mut f.sessions[i];
                    if let Ok((h, _)) = s.opener.open(d) {
                        if h.ptype == PacketType::Punch && !s.closed {
                            s.last_seen = Instant::now();
                        }
                    } else if let Ok((h, body)) = s.ctl_opener.open(d) {
                        if !s.closed {
                            s.last_seen = Instant::now();
                        }
                        if h.ptype == PacketType::Control && s.ctl_budget.allow(Instant::now(), CONTROL_PER_SEC) {
                            if let Ok(Some((msg, _))) = Message::decode(&body) {
                                if let Message::Ping { t_us } = msg {
                                    // Clock-offset probe: answer at once, for active and standby receivers alike.
                                    if !s.closed {
                                        s.send_control(&Message::Pong { echo_us: t_us, t_us: clock_us() }, &sock);
                                    }
                                } else if matches!(msg, Message::Bye { .. }) {
                                    // Sealed, so only the paired device can send it. Stop sending now.
                                    s.closed = true;
                                    if let Some(t) = Instant::now().checked_sub(PEER_TIMEOUT * 2) {
                                        s.last_seen = t;
                                    }
                                    // Undo the redirect right away, unless another receiver is still listening.
                                    if !others_online {
                                        BYE.store(true, Ordering::SeqCst);
                                    }
                                    info!("receiver '{}' said goodbye", s.name);
                                } else if let Message::SetVolume { percent } = msg {
                                    // Sealed, so paired devices only. Forwarded to whoever is playing, below.
                                    let quick = s.vol_fwd_at.is_some_and(|t| t.elapsed() < VOLUME_MIN_GAP);
                                    if !s.closed && !quick {
                                        s.vol_fwd_at = Some(Instant::now());
                                        set_volume = Some(percent);
                                    }
                                } else if let Message::VolumeLevel { percent } = msg {
                                    // Only the playing receiver's level means anything.
                                    if !s.closed && is_active {
                                        s.level = Some(percent);
                                    }
                                } else if matches!(msg, Message::PlayHere) {
                                    // Sealed with this receiver's session key, so only a paired device gets here.
                                    let quick = s.play_here_at.is_some_and(|t| t.elapsed() < PLAY_HERE_MIN_GAP);
                                    if !s.closed && !quick {
                                        s.play_here_at = Some(Instant::now());
                                        play_here = Some((s.peer, s.name.clone()));
                                    }
                                } else if s.closed || !is_active {
                                    // A standby receiver must not retune the shared encoder; it can ask again once active.
                                } else if matches!(msg, Message::SetConfig { .. })
                                    && s.set_config_at.is_some_and(|t| t.elapsed() < SET_CONFIG_MIN_GAP)
                                {
                                    // Too soon after the last retune: dropped, the receiver retries by itself.
                                } else if let Some(reply) = {
                                    if matches!(msg, Message::SetConfig { .. }) {
                                        s.set_config_at = Some(Instant::now());
                                    }
                                    s.ctl.on_message(msg)
                                } {
                                    s.send_control(&reply, &sock);
                                }
                            }
                        }
                    }
                    if let Some(percent) = set_volume {
                        let sock2 = &sock;
                        if let Some(a) = f.sessions.iter_mut().find(|x| Some(x.peer) == active && x.online() && !x.closed) {
                            if a.level.is_some() {
                                a.send_control(&Message::SetVolume { percent }, sock2);
                                a.level = Some(percent); // so the others see it at the next keepalive
                            }
                        }
                    }
                    if let Some((key, name)) = play_here {
                        // Same as `meshwav use`: remembered until someone chooses otherwise.
                        match store::save_preferred(&f.preferred_path, Some(&key)) {
                            Ok(()) => {
                                f.preferred = Some(key);
                                f.update(&sock);
                                info!("receiver '{name}' asked for the audio");
                            }
                            Err(e) => warn!("receiver '{name}' asked for the audio, but the choice could not be saved: {e}"),
                        }
                    }
                }
            }
        });
    }

    {
        let (sock, session) = (sock.try_clone().unwrap(), session.clone());
        std::thread::spawn(move || loop {
            std::thread::sleep(KEEPALIVE);
            session.lock().unwrap().keepalive(&sock);
        });
    }

    // Local control socket (owner-only): `meshwav devices | use | rename` talk to it.
    {
        match control::bind(&control_path) {
            Ok(listener) => {
                let (sock, session, server, authorized_path) = (sock.try_clone().unwrap(), session.clone(), server.clone(), authorized_path.clone());
                let pair_cmd = pair_cmd.clone();
                std::thread::spawn(move || {
                    while let Ok(conn) = listener.accept() {
                        let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut line = String::new();
                        let mut reader = std::io::BufReader::new(&conn);
                        if reader.read_line(&mut line).is_ok() {
                            let reply = if line.trim() == "quit" {
                                // `meshwav-receiver-gui` on Windows has no service manager, so it stops the agent this way.
                                info!("stop requested from the control channel");
                                STOP.store(true, Ordering::SeqCst);
                                "ok".to_string()
                            } else if line.trim() == "pair" {
                                info!("pairing window opened from the command line");
                                pair_cmd()
                            } else {
                                run_command(&line, &server, &session, &sock, &authorized_path)
                            };
                            let _ = writeln!(&conn, "{reply}");
                        }
                    }
                });
            }
            Err(e) => warn!("control socket unavailable at {}: {e}", control_path.display()),
        }
    }

    let want_redirect = !no_redirect && source.is_none();
    #[cfg(not(windows))]
    let redirect = Arc::new(Mutex::new(redirect::Redirect::new(redirect::Pactl, Some(cfg_dir.join("redirect.state")))));
    // Windows has no virtual sink to move apps onto; the output is turned down to 0 instead.
    #[cfg(windows)]
    let redirect = Arc::new(Mutex::new(duck_windows::Duck::new(cfg_dir.join("redirect.state"))));
    let redirect_on = want_redirect
        && match redirect.lock().unwrap().start() {
            Ok(()) => true,
            Err(e) => {
                warn!("redirect unavailable ({e}); capturing without it");
                false
            }
        };
    let _guard = redirect_on.then(|| RedirectGuard(redirect.clone()));
    install_stop_handlers();
    // Ctrl-C and SIGTERM must stop the agent with or without the redirect (the handler only sets a flag).
    {
        let (redirect, session, bye_sock) = (redirect.clone(), session.clone(), sock.try_clone().unwrap());
        std::thread::spawn(move || loop {
            if STOP.load(Ordering::SeqCst) {
                // Tell the receivers, so they stop instead of waiting for a sender that is gone (UDP: three copies).
                for _ in 0..3 {
                    session.lock().unwrap().tell_stopped(&bye_sock);
                    std::thread::sleep(Duration::from_millis(20));
                }
                if redirect_on {
                    redirect.lock().unwrap().shutdown();
                }
                std::process::exit(0);
            }
            if !redirect_on {
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
            let connected = session.lock().unwrap().any_online();
            if BYE.swap(false, Ordering::SeqCst) {
                redirect.lock().unwrap().release();
            }
            redirect.lock().unwrap().tick(connected, Instant::now());
            std::thread::sleep(Duration::from_millis(500));
        });
    }
    let pinned = if cfg!(windows) { Some("default output (loopback)".to_string()) } else if redirect_on { Some(redirect::MONITOR.to_string()) } else { source.clone() };
    let current: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(pinned.clone()));
    let child_pid: Arc<Mutex<Option<u32>>> = Arc::new(Mutex::new(None));
    if pinned.is_none() {
        let (current, child_pid) = (current.clone(), child_pid.clone());
        std::thread::spawn(move || loop {
            let act = active_sources();
            let mut cur = current.lock().unwrap();
            // Stay on the current source while it is still active; otherwise follow the first active one.
            let want = match &*cur {
                Some(c) if act.contains(c) => None,
                _ => act.first().cloned(),
            };
            if let Some(w) = want {
                info!("capturing from {w}");
                *cur = Some(w);
                if let Some(pid) = *child_pid.lock().unwrap() {
                    let _ = Command::new("kill").arg(pid.to_string()).status(); // loop respawns on the new source
                }
            }
            drop(cur);
            std::thread::sleep(Duration::from_millis(500));
        });
    } else {
        info!("capturing from {}", pinned.as_ref().unwrap());
    }

    let mut raw = vec![0u8; frame_samples * 4];
    let mut pcm = vec![0i16; frame_samples * 2];
    let mut out = Vec::with_capacity(1300);
    let (mut ts, mut sent, mut last_report, mut connected) = (0u32, 0u64, Instant::now(), false);
    'outer: loop {
        let source = loop {
            if let Some(src) = current.lock().unwrap().clone() {
                break src;
            }
            std::thread::sleep(Duration::from_millis(200));
        };
        let (mut stdout, mut child) = open_capture(&source);
        *child_pid.lock().unwrap() = child.as_ref().map(|c| c.id());
        loop {
            if stdout.read_exact(&mut raw).is_err() {
                *child_pid.lock().unwrap() = None;
                if let Some(c) = child.as_mut() {
                    let _ = c.wait();
                }
                if pinned.is_some() {
                    error!("capture stream ended");
                    break 'outer;
                }
                // Source vanished or was switched: back off so a dead sink cannot cause a respawn storm.
                std::thread::sleep(Duration::from_millis(250));
                continue 'outer;
            }
            let t_read = clock_us();
            ts = ts.wrapping_add(frame_samples as u32);
            let mut guard = session.lock().unwrap();
            guard.update(&sock);
            let mut exhausted = false;
            match guard.active_session() {
                None => {
                    if connected {
                        info!("receiver timed out; idle");
                        connected = false;
                    }
                }
                Some(sess) => {
                    connected = true;
                    let lossless = cur_codec == CODEC_PCM;
                    let frame: &[u8] = if lossless {
                        &raw // the capture already is 48 kHz stereo s16le: send it untouched
                    } else {
                        for (i, c) in raw.chunks_exact(2).enumerate() {
                            pcm[i] = i16::from_le_bytes([c[0], c[1]]);
                        }
                        let Ok(frame) = enc.encode(&pcm) else {
                            continue;
                        };
                        frame
                    };
                    let h = Header {
                        ptype: PacketType::Audio,
                        stream_id: 0,
                        seq: 0,
                        timestamp: ts,
                        frag_idx: 0,
                        frag_cnt: 1,
                        flags: if lossless { frame_flags(5) | FLAG_PCM } else { frame_flags(cur_frame_ms) },
                    };
                    out.clear();
                    if sess.sealer.seal(h, frame, &mut out).is_err() {
                        exhausted = true;
                    } else {
                        let _ = sock.send_to(&out, sess.addr);
                        sent += 1;
                        if last_timeref.elapsed() >= TIMEREF_EVERY {
                            last_timeref = Instant::now();
                            sess.send_control(&Message::TimeRef { ts, t_us: t_read }, &sock);
                        }
                    }
                    // Apply a requested change after this frame, so the old encoder finishes its frame and
                    // every packet announces the frame size it was actually encoded with.
                    let applied = sess.ctl.take_pending(|k, f, c| {
                        let want_k = if k == 0 { cur_kbps } else { k };
                        let want_f = if f == 0 { cur_frame_ms } else { u32::from(f) };
                        let want_c = if c == CODEC_KEEP { cur_codec } else { c };
                        if want_c == CODEC_PCM {
                            // Lossless is always 5 ms packets of exactly PCM_FRAME_BYTES, so none needs fragmenting.
                            // The Opus settings are only remembered for when the receiver switches back.
                            frame_samples = PCM_FRAME_BYTES / 4;
                            raw.resize(PCM_FRAME_BYTES, 0);
                        } else if want_c != cur_codec || want_f != cur_frame_ms {
                            let e = OpusEncoder::new(want_f * 1000, want_k, false).map_err(|_| REJECT_ENCODER)?;
                            frame_samples = e.frame_samples();
                            enc = e;
                            raw.resize(frame_samples * 4, 0);
                            pcm.resize(frame_samples * 2, 0);
                        } else if want_k != cur_kbps {
                            enc.set_bitrate_kbps(want_k).map_err(|_| REJECT_ENCODER)?;
                        }
                        (cur_kbps, cur_frame_ms, cur_codec) = (want_k, want_f, want_c);
                        if want_c == CODEC_PCM {
                            info!("receiver set lossless PCM (5 ms packets, ~1.5 Mbit/s)");
                        } else {
                            info!("receiver set {want_k} kbit/s, {want_f} ms frames");
                        }
                        Ok((want_k, want_f as u8, want_c))
                    });
                    if let Some(reply) = applied {
                        sess.send_control(&reply, &sock);
                    }
                }
            }
            if exhausted {
                // The receiver reconnects on silence and gets fresh keys from a new handshake.
                error!("sequence space exhausted; dropping the session so the receiver rekeys");
                if let Some(a) = guard.active {
                    guard.sessions.retain(|s| s.peer != a);
                }
                connected = false;
            }
            drop(guard);
            if last_report.elapsed() > Duration::from_secs(10) && connected {
                debug!("sent {sent} packets");
                last_report = Instant::now();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn budget_allows_the_limit_then_drops_until_the_next_second() {
        let mut b = Budget::new();
        let t0 = Instant::now();
        for i in 0..CONTROL_PER_SEC {
            assert!(b.allow(t0, CONTROL_PER_SEC), "message {i} is within the limit");
        }
        assert!(!b.allow(t0, CONTROL_PER_SEC));
        assert!(!b.allow(t0 + Duration::from_millis(900), CONTROL_PER_SEC));
        assert!(b.allow(t0 + Duration::from_millis(1000), CONTROL_PER_SEC), "a new second starts a new window");
    }

    use super::*;

    fn set(req: u16, kbps: u32, frame_ms: u8) -> Message {
        Message::SetConfig { req, kbps, frame_ms, codec: 0 }
    }

    #[test]
    fn valid_request_is_pending_until_applied_then_replied() {
        let mut c = ControlState::default();
        assert_eq!(c.on_message(set(1, 128, 20)), None);
        let r = c.take_pending(|k, f, c| { assert_eq!((k, f, c), (128, 20, 0)); Ok((k, f, 1)) });
        assert_eq!(r, Some(Message::ConfigApplied { req: 1, kbps: 128, frame_ms: 20, codec: 1 }));
        assert_eq!(c.take_pending(|_, _, _| panic!("applied twice")), None);
    }

    #[test]
    fn repeated_request_replays_reply_and_is_not_applied_twice() {
        let mut c = ControlState::default();
        c.on_message(set(5, 96, 0));
        c.take_pending(|k, f, c| Ok((k, if f == 0 { 10 } else { f }, c)));
        let again = c.on_message(set(5, 96, 0));
        assert_eq!(again, Some(Message::ConfigApplied { req: 5, kbps: 96, frame_ms: 10, codec: 0 }));
        assert_eq!(c.take_pending(|_, _, _| panic!("applied twice")), None);
    }

    #[test]
    fn retry_while_pending_stays_silent() {
        let mut c = ControlState::default();
        assert_eq!(c.on_message(set(2, 0, 5)), None);
        assert_eq!(c.on_message(set(2, 0, 5)), None);
        assert!(c.pending.is_some());
    }

    #[test]
    fn out_of_range_values_are_rejected_and_never_applied() {
        let mut c = ControlState::default();
        for (k, f, why) in [(63, 10, REJECT_BITRATE), (257, 10, REJECT_BITRATE), (u32::MAX, 0, REJECT_BITRATE), (128, 7, REJECT_FRAME), (128, 40, REJECT_FRAME), (0, 255, REJECT_FRAME)] {
            let req = (k % 1000) as u16 + u16::from(f);
            assert_eq!(c.on_message(set(req, k, f)), Some(Message::ConfigRejected { req, reason: why }), "{k} {f}");
            assert!(c.pending.is_none());
        }
    }

    #[test]
    fn encoder_failure_is_reported_and_new_request_supersedes_old() {
        let mut c = ControlState::default();
        c.on_message(set(1, 100, 10));
        c.on_message(set(2, 200, 5)); // supersedes the unapplied first request
        let r = c.take_pending(|k, f, _| { assert_eq!((k, f), (200, 5)); Err(REJECT_ENCODER) });
        assert_eq!(r, Some(Message::ConfigRejected { req: 2, reason: REJECT_ENCODER }));
    }

    #[test]
    fn other_messages_are_ignored() {
        let mut c = ControlState::default();
        assert_eq!(c.on_message(Message::Bye { reason: 0 }), None);
        assert_eq!(c.on_message(Message::ConfigApplied { req: 1, kbps: 1, frame_ms: 1, codec: 1 }), None);
        assert!(c.pending.is_none());
    }

    #[test]
    fn unknown_codec_is_rejected_and_pcm_is_accepted() {
        let mut c = ControlState::default();
        for codec in [3u8, 4, 255] {
            assert_eq!(c.on_message(Message::SetConfig { req: 10 + u16::from(codec), kbps: 0, frame_ms: 0, codec }), Some(Message::ConfigRejected { req: 10 + u16::from(codec), reason: REJECT_CODEC }));
            assert!(c.pending.is_none());
        }
        assert_eq!(c.on_message(Message::SetConfig { req: 1, kbps: 0, frame_ms: 0, codec: CODEC_PCM }), None);
        assert_eq!(c.pending, Some((1, 0, 0, CODEC_PCM)));
    }
}
