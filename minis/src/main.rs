//! `siboot` for Open Minis: installs SideInstaller onto the iPhone it runs on,
//! with no computer and no paid certificate.
//!
//! Open Minis (App Store) runs Alpine Linux on an ARM64 build of iSH, so this is
//! an ordinary static aarch64 Linux binary built on the same vendored idevice
//! and isideload as SideInstaller. It pairs this iPhone with itself too:
//! Minis 1.16 advertises the pairing host for it (pairing.rs, bridge.rs).
//! Where Minis can't, the pairing comes from rootshell, another App Store app,
//! whose siboot-pair (../rootshell) hands the file over on the iPhone's
//! loopback (see README.md).
//!
//! The steps:
//! 1 check · 2 pairing · 3 connect · 4 Apple ID · 5 sign · 6 install · 7 hand over.
//! `siboot developer-mode` runs 1–3, then asks for Developer Mode (devmode.rs).
//!
//! The Apple ID password goes only to Apple (as an SRP proof, via isideload) and
//! is never written to disk or logged. Like SideInstaller, the developer token
//! and signing key are kept, in ~/.siboot/isideload, so a second run needn't
//! sign in again. The Apple Accounts that signed in are kept too, by email, in
//! ~/.siboot/apple-accounts (saved.rs): a later run offers them, and asks for
//! the password only once Apple wants it again.
//!
//! In Open Minis the run shows as a page in Minis's browser, served on this
//! iPhone's loopback, and asks its questions there (web.rs); `--terminal`
//! keeps it in the terminal.

mod account;
mod apps;
mod history;
mod bridge;
mod devmode;
mod download;
mod fail;
#[cfg(test)]
mod fake_iphone;
mod install;
mod keepalive;
mod pairing;
mod preflight;
mod report;
mod saved;
mod seed;
mod sign;
mod team;
mod tunnel;
mod ui;
mod web;
mod webhook;

// rust-core's saved-session sign-in, compiled here unchanged so siboot signs in
// exactly as SideInstaller does (anisette identity rules, -80046 skip, token
// reuse). `crate::error_text` is the path it expects.
#[allow(dead_code)]
#[path = "../../SideInstaller/rust-core/src/apple_session.rs"]
mod apple_session;
#[allow(dead_code)]
#[path = "../../SideInstaller/rust-core/src/error_text.rs"]
mod error_text;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use fail::{Fail, Result};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Steps in the full run. Plain output's numbering stays fixed for `check`
/// and `connect`, so it means the same thing in every install mode.
const STAGES: usize = 7;
/// `developer-mode`: the install's first three steps, then Developer Mode.
const DEVMODE_STAGES: usize = 4;
/// The steps' names on the live screen, in order.
const STEP_NAMES: [&str; STAGES] = [
    "ตรวจสอบ", "จับคู่", "เชื่อมต่อ", "Apple ID", "ลงนาม", "ติดตั้ง", "เสร็จสิ้น",
];
const DEVMODE_NAME: &str = "โหมดนักพัฒนา";

/// LocalDevVPN's address for this iPhone: traffic to it comes back to the
/// device's own services.
const DEFAULT_DEVICE_IP: Ipv4Addr = Ipv4Addr::new(10, 7, 0, 1);
/// The device's RPPairing listener (remoted), as SideInstaller dials it. It's
/// nearly always there, and step 1 looks for it when it isn't (preflight.rs).
const DEFAULT_RP_PORT: u16 = 49152;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    /// Every step.
    All,
    /// Step 1 only.
    Check,
    /// Steps 1-3: pair, or take the pairing, and prove the tunnel works with it.
    Connect,
    /// Steps 1-3, then show Developer Mode in Settings (or turn it on).
    DeveloperMode,
    /// Sign in and export this account's signing certificate as a `.p12`.
    ExportCert,
    /// Steps 1-3, then list the installed apps and when they expire.
    List,
    /// Show this device's install history. No device or account needed.
    History,
    /// Copy `~/.siboot` to a folder. No device or account needed.
    Backup,
    /// Copy a backup back over `~/.siboot`. No device or account needed.
    Restore,
    /// Re-sign and reinstall every IPA kept in `~/.siboot/kept`, to renew them
    /// before they expire.
    Renew,
}

#[derive(Clone)]
pub struct Args {
    pub command: Command,
    /// With `developer-mode`: turn it on, not only show it.
    pub turn_on: bool,
    pub verbose: bool,
    /// Plain lines, not the live screen.
    pub plain: bool,
    /// The run as a page in Open Minis's browser (`--web`), or in the terminal
    /// (`--terminal`). Neither: the page where there's Minis to show it.
    pub web: Option<bool>,
    pub device: SocketAddr,
    /// ~/.siboot: the pairing file, isideload's store, downloads.
    pub home: PathBuf,
    pub pairing_file: Option<PathBuf>,
    pub apple_id: Option<String>,
    /// Every `--ipa` given, in order. The first is what step 1 prepares; the
    /// rest are signed and installed after it in the same run.
    pub ipas: Vec<String>,
    pub anisette: Option<String>,
    /// With `export-cert`: where to write the `.p12`, and the password to
    /// encrypt it with (else it's asked on the terminal).
    pub out: Option<PathBuf>,
}

impl Args {
    /// The first `--ipa`, which step 1 prepares (the rest follow it).
    pub fn ipa_first(&self) -> Option<&str> {
        self.ipas.first().map(String::as_str)
    }

    pub fn pairing_path(&self) -> PathBuf {
        self.pairing_file
            .clone()
            .unwrap_or_else(|| self.home.join("rp_pairing_file.plist"))
    }
}

fn default_home() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| ".".into());
    home.join(".siboot")
}

/// Only hand a pairing file to this installer family, never to an arbitrary
/// IPA chosen by the user. The Apple team suffix is exactly ten uppercase
/// letters or digits, as `isideload` signs these app identifiers.
fn receives_pairing(bundle_id: &str) -> bool {
    ["com.aelsign.app.", "com.frizzlem.sideinstaller."]
        .iter()
        .any(|prefix| {
            bundle_id.strip_prefix(*prefix).is_some_and(|team| {
                team.len() == 10
                    && team
                        .bytes()
                        .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
            })
        })
}

enum Parsed {
    Run(Args),
    Help,
    Version,
}

fn parse_args(argv: impl IntoIterator<Item = String>) -> std::result::Result<Parsed, String> {
    let mut args = Args {
        command: Command::All,
        turn_on: false,
        verbose: false,
        plain: false,
        web: None,
        device: SocketAddr::new(IpAddr::V4(DEFAULT_DEVICE_IP), DEFAULT_RP_PORT),
        home: default_home(),
        pairing_file: None,
        apple_id: None,
        ipas: Vec::new(),
        anisette: None,
        out: None,
    };
    let mut argv = argv.into_iter();
    let mut command_seen = false;
    while let Some(arg) = argv.next() {
        let mut value = |flag: &str| argv.next().ok_or(format!("{flag} needs a value"));
        match arg.as_str() {
            "-h" | "--help" | "help" => return Ok(Parsed::Help),
            "-V" | "--version" => return Ok(Parsed::Version),
            "-v" | "--verbose" => args.verbose = true,
            "--plain" => args.plain = true,
            "--web" => args.web = Some(true),
            "--terminal" => args.web = Some(false),
            "--device-ip" => {
                let ip: IpAddr = value("--device-ip")?
                    .parse()
                    .map_err(|_| "--device-ip needs an IP address".to_string())?;
                args.device.set_ip(ip);
            }
            "--port" => {
                let port = value("--port")?
                    .parse()
                    .map_err(|_| "--port needs a port number".to_string())?;
                args.device.set_port(port);
            }
            "--home" => args.home = PathBuf::from(value("--home")?),
            "--pairing-file" => args.pairing_file = Some(PathBuf::from(value("--pairing-file")?)),
            "--apple-id" => args.apple_id = Some(value("--apple-id")?),
            "--ipa" => args.ipas.push(value("--ipa")?),
            "--anisette" => args.anisette = Some(value("--anisette")?),
            "--turn-on" => args.turn_on = true,
            "--out" => args.out = Some(PathBuf::from(value("--out")?)),
            "check" | "connect" | "developer-mode" | "export-cert" | "list" | "history"
            | "backup" | "restore" | "renew" if !command_seen => {
                command_seen = true;
                args.command = match arg.as_str() {
                    "check" => Command::Check,
                    "connect" => Command::Connect,
                    "export-cert" => Command::ExportCert,
                    "list" => Command::List,
                    "history" => Command::History,
                    "backup" => Command::Backup,
                    "restore" => Command::Restore,
                    "renew" => Command::Renew,
                    _ => Command::DeveloperMode,
                };
            }
            other => return Err(format!("unrecognised argument `{other}`")),
        }
    }
    if args.turn_on && args.command != Command::DeveloperMode {
        return Err("--turn-on goes with `siboot developer-mode`".into());
    }
    Ok(Parsed::Run(args))
}

/// Kept narrow: Minis's terminal is an iPhone's, about 45 columns upright.
fn usage() {
    use std::io::IsTerminal;
    let styled = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    let head = |text: &str| if styled { format!("\x1b[1m{text}\x1b[0m") } else { text.to_string() };
    let flag = |text: &str| if styled { format!("\x1b[36m{text}\x1b[0m") } else { text.to_string() };
    println!(
        "\
{name} {VERSION}
Installs a selected IPA onto this iPhone, from
Open Minis, with your own Apple Account.

{usage}
  siboot [command] [options]

  With no command, every step runs:
  check, pair, connect, sign in, sign the
  selected IPA, and install it. AelSign gets the
  pairing file; other apps do not.

{commands}
  {check}
      Only check that LocalDevVPN, this iPhone
      and the internet are ready.
  {connect}
      Check, pair, and only open the tunnel
      with the pairing.
  {devmode}
      Connect, and if Developer Mode is off, show
      its switch under Settings › Privacy &
      Security. Sends nothing when it's on. With
      --turn-on, turn it on instead, after
      asking: the iPhone restarts. iOS allows
      that only without a passcode; with one,
      siboot shows the switch instead.
  {list}
      Connect, and show the apps installed on this iPhone
      that will expire, with how many days are left.
      Needs no Apple Account.
  {history}
      Show this device's recent installs (name, version, when).
      Works offline, with no iPhone and no Apple Account.
  {renew}
      Re-sign and reinstall every IPA kept from earlier runs
      (~/.siboot/kept), renewing them before they expire.
      Reuses the saved pairing and sign-in.
  {backup}
      Copy ~/.siboot to the folder given by --out, or restore
      one with: restore --out FOLDER. Keeps the pairing,
      the sign-in token and the signing key, so a new iPhone
      needn't pair or sign in again. Holds secrets: keep it safe.
  {restore}
      Copy a backup made with backup back over ~/.siboot.
  {exportcert}
      Sign in and write this account's signing
      certificate as a .p12 (key + certificate),
      protected by a password you choose. Saves to
      the Minis shared folder by default, so the
      Files app can take it out. --out picks the
      path; SIBOOT_P12_PASSWORD supplies the
      password instead of the prompt. The web page
      also offers this right after an install.

{options}
  {apple_id}
      Apple Account to sign with (else
      SIBOOT_APPLE_ID, else it offers the
      saved ones, or asks). The password
      comes from SIBOOT_PASSWORD or a prompt
      that shows only dots, and only when
      Apple wants it.
  {ipa}
      Use this IPA instead of the latest release.
      In the web page, choose from Files when
      this option is omitted.
  {out}
      With export-cert: where to write the .p12
      (default /var/minis/shared/signing-certificate.p12,
      which shows in the Files app).
  {anisette}
      Sign in through this anisette server only.
  {turn_on}
      With developer-mode: turn it on, not only
      show it.
  {device_ip}
      LocalDevVPN's address for this iPhone
      (default {ip}).
  {port}
      The iPhone's RPPairing port (default {rp}).
      When nothing answers there, siboot looks
      on the iPhone's other ports.
  {pairing_file}
      Default ~/.siboot/rp_pairing_file.plist.
  {home}
      Where siboot keeps its files (default
      ~/.siboot).
  {terminal}
      Answer here in the terminal, not on the
      page in Minis's browser.
  {plain}
      Plain lines instead of the live screen
      in the terminal.
  {web}
      The page even outside Minis: siboot
      prints its address.
  {verbose}
      Show the underlying protocol and library
      errors (plain lines, too).
  {help}
      Show this message.

{needs}
  iOS 27 or later, Developer Mode on, Wi-Fi,
  LocalDevVPN (App Store) connected, and
  Open Minis 1.16 or later: siboot stops in
  an older one.",
        name = head("siboot"),
        usage = head("USAGE"),
        commands = head("COMMANDS"),
        options = head("OPTIONS"),
        needs = head("NEEDS"),
        check = flag("check"),
        connect = flag("connect"),
        devmode = flag("developer-mode"),
        exportcert = flag("export-cert"),
        list = flag("list"),
        history = flag("history"),
        backup = flag("backup"),
        renew = flag("renew"),
        restore = flag("restore"),
        apple_id = flag("--apple-id EMAIL"),
        ipa = flag("--ipa PATH|URL"),
        out = flag("--out PATH"),
        anisette = flag("--anisette URL"),
        turn_on = flag("--turn-on"),
        device_ip = flag("--device-ip IP"),
        port = flag("--port N"),
        pairing_file = flag("--pairing-file PATH"),
        home = flag("--home DIR"),
        plain = flag("--plain"),
        web = flag("--web"),
        terminal = flag("--terminal"),
        verbose = flag("-v, --verbose"),
        help = flag("-h, --help"),
        ip = DEFAULT_DEVICE_IP,
        rp = DEFAULT_RP_PORT,
    );
}

fn main() -> ExitCode {
    let started_at = std::time::Instant::now();
    let parsed = match parse_args(std::env::args().skip(1)) {
        Ok(p) => p,
        Err(problem) => {
            eprintln!("siboot: {problem}");
            eprintln!("try `siboot --help`");
            return ExitCode::from(2);
        }
    };
    let args = match parsed {
        Parsed::Help => {
            usage();
            return ExitCode::SUCCESS;
        }
        Parsed::Version => {
            println!("siboot {VERSION}");
            return ExitCode::SUCCESS;
        }
        Parsed::Run(args) => args,
    };

    // Served before anything is shown, so the page gets every event.
    let page = if args.web.unwrap_or_else(web::available) {
        match web::start() {
            Ok(url) => Some(url),
            Err(e) => {
                eprintln!("siboot: couldn't serve the page ({e}), so it runs here instead");
                None
            }
        }
    } else {
        None
    };
    ui::init(args.verbose, args.plain || page.is_some());
    init_logging(args.verbose);
    ui::header(
        VERSION,
        if args.command == Command::DeveloperMode {
            "Shows Developer Mode, or turns it on."
        } else if page.is_some() {
            "ลงนามและติดตั้ง IPA ที่เลือกไว้ลงเครื่องนี้"
        } else {
            "ติดตั้ง SideInstaller ลงเครื่องนี้"
        },
    );
    if let Some(url) = &page {
        show_page(url);
    }

    // Two workers: the software TCP stack inside the tunnel keeps moving while
    // a foreground task waits on it, and threads are cheap next to emulation.
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            ui::failure("Couldn't start the async runtime.", &e.to_string());
            ui::close();
            return ExitCode::FAILURE;
        }
    };

    if page.is_some() {
        // A question waits for the page with this thread blocked, so the
        // select below can't see Ctrl-C then. A task on a worker can.
        runtime.spawn(async {
            if tokio::signal::ctrl_c().await.is_ok() {
                ui::stop_now("Stopped with Ctrl-C.");
            }
        });
    }
    let outcome = runtime.block_on(async {
        tokio::select! {
            outcome = pipeline(&args) => outcome,
            _ = tokio::signal::ctrl_c() => Err(Fail::by_user("Stopped with Ctrl-C.")),
        }
    });
    // Report the run to the optional Discord webhook: success or failure, with
    // only non-identifying facts. Runs here so every outcome is reported.
    {
        let facts = run_facts().lock().map(|f| (f.app.clone(), f.version.clone(), f.ios.clone()));
        let (app, version, ios) = facts.unwrap_or((None, None, None));
        let ok = outcome.is_ok();
        let seconds = started_at.elapsed().as_secs();
        if webhook::configured() {
            let count = webhook::next_count(&args.home);
            runtime.block_on(webhook::send(webhook::Notice {
                app: app.as_deref().unwrap_or("AelSign"),
                version: version.as_deref(),
                ios: ios.as_deref().unwrap_or("unknown"),
                ok,
                seconds,
                count,
            }));
        }
    }
    let code = match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(f) => {
            ui::failure(&f.advice, &f.raw);
            report::after_failure(&args, &f);
            ExitCode::FAILURE
        }
    };
    ui::close();
    code
}

/// Opens the page in Minis's browser, and opens it again whenever return is
/// pressed in the terminal, for a page swiped away. These lines are for the
/// terminal only, and kept out of the log: the address carries the key.
fn show_page(url: &str) {
    web::on_stop(|| ui::stop_now("Stopped from the page."));
    if web::show(url) {
        println!("      The page is open in Minis's browser. Closed it?");
        println!("      Press return here to open it again.");
        println!("      To type here instead, stop with Ctrl-C");
        println!("      and run siboot --terminal.");
        let url = url.to_string();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::stdin().lock().lines() {
                if line.is_err() {
                    break;
                }
                web::show(&url);
            }
        });
    } else {
        println!("      Open this in a browser on this iPhone, and");
        println!("      keep this terminal open:");
        println!("      {url}");
    }
}

/// idevice's and isideload's own logs go to stderr: warnings by default, and
/// everything they say with `--verbose`. The run's log (`report.rs`) keeps
/// what they say at info and above either way: debug can carry what Apple
/// and the anisette server send.
///
/// hyper-util warns on every connection that the socket refused
/// `TCP_USER_TIMEOUT`, which iSH doesn't implement; the connection is fine, so
/// that warning only shows with `--verbose`.
fn init_logging(verbose: bool) {
    use tracing_subscriber::filter::{LevelFilter, Targets};
    use tracing_subscriber::prelude::*;

    let level = if verbose { LevelFilter::DEBUG } else { LevelFilter::WARN };
    let quiet = if verbose { LevelFilter::DEBUG } else { LevelFilter::ERROR };
    let filter = Targets::new().with_default(level).with_target("hyper_util", quiet);
    // On the live screen, above its live area, so a warning doesn't tear it.
    if ui::is_live() {
        let fmt = tracing_subscriber::fmt::layer()
            .with_writer(ui::LogLines)
            .with_ansi(false)
            .with_target(false)
            .without_time()
            .with_filter(filter);
        let _ = tracing_subscriber::registry().with(fmt).with(record_layer()).try_init();
    } else {
        let fmt = tracing_subscriber::fmt::layer()
            .with_writer(std::io::stderr)
            .with_target(verbose)
            .without_time()
            .with_filter(filter);
        let _ = tracing_subscriber::registry().with(fmt).with(record_layer()).try_init();
    }
}

/// The libraries' lines at info and above, into the run's log.
fn record_layer<S>() -> impl tracing_subscriber::Layer<S>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    use tracing_subscriber::filter::{LevelFilter, Targets};
    use tracing_subscriber::Layer as _;

    let kept = Targets::new()
        .with_default(LevelFilter::INFO)
        .with_target("hyper_util", LevelFilter::ERROR);
    tracing_subscriber::fmt::layer()
        .with_writer(ui::RecordLines)
        .with_ansi(false)
        .with_target(true)
        .without_time()
        .with_filter(kept)
}

/// Facts pipeline learns that the end-of-run webhook needs. Filled in when a
/// device is described and an app is signed; read once in `main`.
pub struct RunFacts {
    pub app: Option<String>,
    pub version: Option<String>,
    pub ios: Option<String>,
}

pub fn run_facts() -> &'static std::sync::Mutex<RunFacts> {
    static FACTS: std::sync::Mutex<RunFacts> = std::sync::Mutex::new(RunFacts {
        app: None,
        version: None,
        ios: None,
    });
    &FACTS
}

async fn pipeline(args: &Args) -> Result<()> {
    std::fs::create_dir_all(&args.home)
        .map_err(|e| Fail::new(format!("Couldn't create {}.", args.home.display()), e.to_string()))?;

    let devmode = args.command == Command::DeveloperMode;
    match args.command {
        Command::All => ui::plan(&STEP_NAMES, STAGES),
        Command::Check => ui::plan(&STEP_NAMES[..1], STAGES),
        Command::Connect => ui::plan(&STEP_NAMES[..3], STAGES),
        Command::DeveloperMode => {
            let mut names = STEP_NAMES[..3].to_vec();
            names.push(DEVMODE_NAME);
            ui::plan(&names, DEVMODE_STAGES);
        }
        Command::ExportCert => ui::plan(&STEP_NAMES[..1], STAGES),
        Command::List => ui::plan(&STEP_NAMES[..3], STAGES),
        Command::History | Command::Backup | Command::Restore => ui::plan(&STEP_NAMES[..1], STAGES),
        Command::Renew => ui::plan(&STEP_NAMES, STAGES),
    }
    // These three never touch the iPhone or Apple, so they run before any
    // checking: history is a local file, and backup/restore copy a folder.
    match args.command {
        Command::History => {
            history::show(&args.home, 20);
            ui::finish("ประวัติการติดตั้ง", &["ดูทั้งหมดได้ในไฟล์ history.jsonl ในโฟลเดอร์ ~/.siboot"]);
            return Ok(());
        }
        Command::Backup => return copy_siboot(args, Direction::Backup),
        Command::Restore => return copy_siboot(args, Direction::Restore),
        _ => {}
    }

    // In the web workflow, choose what to install first: a known signer (which
    // downloads by URL) or the user's own IPA from Files. `--ipa` still wins.
    let ipa_choice = if args.command == Command::All && args.ipas.is_empty() && web::page().is_some()
    {
        match web::choose_ipa_source() {
            Some(choice) => Some(choice),
            None => return Err(Fail::by_user("Stopped before choosing an IPA.")),
        }
    } else {
        None
    };
    let (uploaded_ipa, ipa_url) = match ipa_choice {
        Some(web::IpaChoice::Upload(upload)) => (Some(upload), None),
        Some(web::IpaChoice::Download { url, name }) => {
            ui::status(&format!("preparing {name} for download"));
            (None, Some((name, url)))
        }
        None => (None, None),
    };
    let certificate_mode = if args.command == Command::All && web::page().is_some() {
        web::choose_certificate_mode()
            .ok_or_else(|| Fail::by_user("Stopped before choosing a signing certificate mode."))?
    } else {
        web::CertificateMode::Automatic
    };
    // The page uploads the chosen `.p12` (and its password) now, so it's ready
    // for signing once we've signed in; the temp file is removed at the end.
    let own_p12 = if certificate_mode == web::CertificateMode::OwnP12 {
        Some(
            web::choose_p12()
                .ok_or_else(|| Fail::by_user("Stopped before choosing a signing certificate."))?,
        )
    } else {
        None
    };
    // A page choice replaces whatever `--ipa` said; otherwise the flags stay.
    let mut effective_args = match (&uploaded_ipa, ipa_url) {
        (Some(upload), _) => Args {
            ipas: vec![upload.path.to_string_lossy().into_owned()],
            ..args.clone()
        },
        (_, Some((_, url))) => Args {
            ipas: vec![url.to_string()],
            ..args.clone()
        },
        (None, None) => args.clone(),
    };
    // `renew` signs and installs whatever earlier runs kept, unless explicit
    // `--ipa` arguments say otherwise.
    if args.command == Command::Renew && effective_args.ipas.is_empty() {
        effective_args.ipas = kept_ipas(&effective_args.home)?;
    }
    let args = &effective_args;

    // Warn about apps that are about to stop opening, so a renewal isn't
    // discovered only when one refuses to launch. Free Apple Accounts last
    // 7 days, so 5 is the last comfortable moment.
    if args.command == Command::All {
        let stale: Vec<history::Record> = history::read(&args.home)
            .into_iter()
            .filter(|r| r.ok && r.days_ago() >= 5)
            .collect();
        if let Some(oldest) = stale.first() {
            ui::warn(&format!(
                "{} ติดตั้งไว้นาน {} วันแล้ว — แอปฟรีจะหมดอายุที่ 7 วัน ใช้ siboot renew เพื่อต่ออายุ",
                oldest.name,
                oldest.days_ago()
            ));
        }
    }

    // Before the request, a failure also says what siboot can't do without the
    // tunnel.
    let note = |f: Fail| if devmode { devmode::unreachable_note(f) } else { f };

    if devmode {
        ui::step(1, "Checking LocalDevVPN and this iPhone");
    } else {
        ui::step(1, "Checking the internet, LocalDevVPN and this iPhone");
    }
    let checked = preflight::run(args).await.map_err(note)?;
    ui::done(&match &checked.ipa {
        Some(ipa) if args.command == Command::All => format!("{} · the iPhone answers", ipa.name()),
        _ if checked.online => "online, and the iPhone answers".into(),
        _ => "the iPhone answers".into(),
    });
    if args.command == Command::Check {
        ui::finish("Ready", &["Run siboot to install SideInstaller."]);
        return Ok(());
    }
    if args.command == Command::ExportCert {
        return export_certificate(args).await;
    }
    // The rest dials where the iPhone answered, which isn't the port asked
    // for when its pairing service started on another one.
    let args = &Args {
        device: checked.device,
        ..args.clone()
    };
    // Got in step 1, before LocalDevVPN had to be the VPN that's on.
    let ipa = checked.ipa;

    ui::step(2, "Pairing this iPhone with siboot");
    let pairing_path = args.pairing_path();
    let source = pairing::ensure(args, &pairing_path).await.map_err(note)?;
    ui::done(match source {
        pairing::Source::Saved => "the saved pairing still works",
        pairing::Source::Rootshell => "taken from rootshell",
        pairing::Source::Minis => "paired here in Minis",
    });

    ui::step(3, "Connecting to this iPhone through LocalDevVPN");
    let mut connection = tunnel::open(args.device, &pairing_path).await.map_err(note)?;
    let device = connection.describe().await.map_err(note)?;
    if let Ok(mut facts) = run_facts().lock() {
        facts.ios = Some(device.ios_version.clone());
    }
    ui::device(&device.name, &device.product_type, &device.ios_version, &device.udid);
    ui::ok(&format!(
        "{} — {} on iOS {}",
        device.name, device.product_type, device.ios_version
    ));
    ui::detail(&format!("UDID {}", device.udid));
    ui::done(&format!("{} · iOS {}", device.name, device.ios_version));
    if args.command == Command::Connect {
        ui::finish("The tunnel works", &["This iPhone accepts the pairing file, and the tunnel opens with it."]);
        return Ok(());
    }
    if devmode {
        ui::step(4, "Asking this iPhone for Developer Mode");
        return developer_mode(args, &mut connection).await;
    }
    if args.command == Command::List {
        let apps = apps::list(&mut connection).await?;
        let soon = apps::report(&apps);
        ui::finish(
            &format!("{} แอปที่หมดอายุ", apps.len()),
            &[if soon > 0 {
                "มีแอปที่หมดอายุภายใน 2 วัน — ติดตั้งใหม่ด้วย siboot เพื่อต่ออายุ"
            } else {
                "ทุกแอปยังไม่หมดอายุในเร็ว ๆ นี้"
            }],
        );
        return Ok(());
    }
    // The connection is closed here: iOS drops an idle tunnel during sign-in and
    // signing anyway, so a fresh one is opened to install (as Side by Side does).
    drop(connection);

    ui::step(4, "Signing in to your Apple Account");
    let mut session = account::sign_in(args).await?;
    if let Some(p12) = &own_p12 {
        ui::status("checking your signing certificate");
        let archive = std::fs::read(&p12.path)
            .map_err(|e| Fail::new("Couldn't read the chosen .p12 certificate.", e.to_string()))?;
        let cert = session
            .sideloader
            .import_p12(&archive, &p12.password)
            .await
            .map_err(|e| {
                let text = crate::error_text::report_text(&e);
                Fail::new(
                    "The .p12 certificate couldn't be used with this Apple team. It must match a development certificate on the team, and its key is never sent anywhere except this iPhone.",
                    text,
                )
            })?;
        let name = cert
            .name
            .as_deref()
            .or(cert.machine_name.as_deref())
            .unwrap_or("certificate");
        let serial = cert.serial_number.as_deref().unwrap_or("unknown serial");
        ui::ok(&format!("signing with {name} ({serial})"));
        ui::done("certificate accepted");
    }
    ui::done(&session.team);

    ui::step(5, "Signing the selected IPA for this iPhone");
    let ipa = ipa.ok_or_else(|| Fail::new("siboot has no IPA to sign.", "step 1 got none"))?;
    let signed = sign::sign(&mut session, &ipa.path, &device, certificate_mode).await?;
    if let Ok(mut facts) = run_facts().lock() {
        facts.app = Some(signed.name.clone());
        facts.version = signed.version.clone();
    }
    ui::done(&match &signed.version {
        Some(version) => format!("{} {version} signed", signed.name),
        None => format!("{} signed", signed.name),
    });

    ui::step(6, "Installing it");
    install_and_record(args, &signed, Some(ipa.path.as_path())).await?;
    let mut signed = signed;

    // Any further `--ipa` arguments are signed and installed in the same run,
    // reusing the pairing, the sign-in and the certificate.
    let extras: Vec<String> = args.ipas.iter().skip(1).cloned().collect();
    for (n, extra) in extras.iter().enumerate() {
        ui::status(&format!("ไฟล์เพิ่มเติม {}/{}: {extra}", n + 1, extras.len()));
        let path = PathBuf::from(extra);
        if !path.is_file() {
            ui::warn(&format!("ข้าม {extra}: ไม่พบไฟล์"));
            continue;
        }
        match sign::sign(&mut session, &path, &device, certificate_mode).await {
            Ok(next) => {
                install_and_record(args, &next, Some(path.as_path())).await?;
                signed = next;
            }
            Err(e) => {
                ui::warn(&format!("ข้าม {extra}: {}", e.advice));
            }
        }
    }

    ui::step(7, "Finishing installation");
    if receives_pairing(&signed.bundle_id) {
        ui::activity("handing the pairing to AelSign");
        // A fresh tunnel: the install above closed its own.
        let mut handoff = tunnel::open(args.device, &pairing_path).await?;
        seed::hand_over(&mut handoff, &signed.bundle_id, &pairing_path).await?;
        ui::done("AelSign has its pairing");
    } else {
        ui::note("Pairing handoff skipped for this IPA.");
        ui::done("installation complete");
    }

    if receives_pairing(&signed.bundle_id) {
        let label = format!("Open {}", signed.name);
        ui::link(&label, "sideinstaller://");
    }
    // On the page, offer to save the signing certificate too: that is where a
    // .p12 is actually useful (ESign, Ksign, AltStore), and it is the only
    // place the user can be asked for its password mid-run.
    let mut saved_p12: Option<String> = None;
    if web::page().is_some()
        && ui::confirm("บันทึกใบรับรอง .p12 ไว้ใช้กับแอปอื่นด้วยไหม?", false)
    {
        let out = default_p12_path(&args.home);
        match save_p12(&mut session, &out).await {
            Ok(path) => saved_p12 = Some(path.display().to_string()),
            Err(e) => ui::warn(&format!("บันทึก .p12 ไม่ได้: {}", e.advice)),
        }
    }

    // Optional, privacy-light notice to the build's host is sent at the very
    // end, in `main`, so a failed run is reported too.
    let mut notes: Vec<&str> = vec![
        "Open it from your Home Screen. The first time, iOS asks you to trust your Apple \
         Account: Settings › General › VPN & Device Management.",
        team::lasts(session.kind, session.first),
    ];
    let saved_line;
    if let Some(path) = &saved_p12 {
        saved_line = format!("ใบรับรอง .p12 อยู่ที่ {path} — เปิดแอป Files เพื่อเอาไปใช้กับ ESign/Ksign");
        notes.push(&saved_line);
    }
    ui::finish(&format!("{} is installed", signed.name), &notes);
    Ok(())
}


/// Install one signed app and record it in the history. Shared by the first
/// `--ipa` and every extra one, so a multi-file run reports each the same way.
async fn install_and_record(
    args: &Args,
    signed: &sign::Signed,
    source_ipa: Option<&Path>,
) -> Result<()> {
    let pairing_path = args.pairing_path();
    let mut connection = tunnel::open(args.device, &pairing_path).await?;
    let uploaded = install::install(&mut connection, &signed.app_dir).await?;
    ui::ok(&format!("{} installed ({})", signed.name, signed.bundle_id));
    history::record(
        &args.home,
        history::Record {
            at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            name: signed.name.clone(),
            bundle_id: Some(signed.bundle_id.clone()),
            version: signed.version.clone(),
            ok: true,
        },
    );
    // Keep the source IPA so `siboot renew` can re-sign it later without the
    // user finding the file again. The name is the app's, so a later version
    // replaces it rather than piling up.
    if let Some(source) = source_ipa {
        if let Some(name) = kept_name(signed) {
            let kept_dir = args.home.join("kept");
            let _ = std::fs::create_dir_all(&kept_dir);
            let _ = std::fs::copy(source, kept_dir.join(name));
        }
    }
    ui::done(&format!("installed · {uploaded}"));
    Ok(())
}

/// Every IPA kept by an earlier install, newest name first, for `renew`.
fn kept_ipas(home: &Path) -> Result<Vec<String>> {
    let dir = home.join("kept");
    let mut paths: Vec<String> = match std::fs::read_dir(&dir) {
        Ok(entries) => entries
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "ipa"))
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    };
    paths.sort();
    if paths.is_empty() {
        return Err(Fail::new(
            "ไม่มี IPA ที่เก็บไว้ให้ต่ออายุ",
            format!("{} is empty", dir.display()),
        ));
    }
    Ok(paths)
}

/// The file name an app's kept IPA gets, e.g. `ESign-1.0.ipa`.
fn kept_name(signed: &sign::Signed) -> Option<String> {
    let safe: String = signed
        .name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    if safe.is_empty() {
        return None;
    }
    Some(match &signed.version {
        Some(v) => format!("{safe}-{v}.ipa"),
        None => format!("{safe}.ipa"),
    })
}

/// Which way `siboot backup` / `siboot restore` copy.
enum Direction {
    Backup,
    Restore,
}

/// Copy `~/.siboot` to `--out`, or a backup in `--out` back over it.
///
/// The point is moving to a new iPhone without pairing and signing in again:
/// the pairing file, the anisette identity and the sign-in token all live in
/// that folder. It therefore holds secrets, so a restore only writes files it
/// was given and never deletes anything already there.
fn copy_siboot(args: &Args, direction: Direction) -> Result<()> {
    let other = args
        .out
        .clone()
        .ok_or_else(|| Fail::by_user("ต้องระบุโฟลเดอร์ด้วย --out"))?;
    let (from, to, verb) = match direction {
        Direction::Backup => (&args.home, &other, "สำรองข้อมูลไปยัง"),
        Direction::Restore => (&other, &args.home, "กู้คืนจาก"),
    };
    if !from.is_dir() {
        return Err(Fail::new(
            format!("ไม่พบโฟลเดอร์ {}", from.display()),
            "nothing to copy".to_string(),
        ));
    }
    ui::activity(&format!("{verb} {}", to.display()));
    let (files, bytes) = copy_tree(from, to)?;
    ui::ok(&format!("คัดลอก {files} ไฟล์ ({:.1} KB)", bytes as f64 / 1024.0));
    ui::finish(
        match direction {
            Direction::Backup => "สำรองข้อมูลแล้ว",
            Direction::Restore => "กู้คืนแล้ว",
        },
        &[
            "โฟลเดอร์นี้มีการจับคู่และข้อมูลลงชื่อเข้าใช้ Apple — เก็บเป็นความลับ อย่าแชร์",
            "ย้ายไปเครื่องใหม่: คัดลอกโฟลเดอร์ไปวางใน Minis แล้วรัน siboot restore --out <โฟลเดอร์>",
        ],
    );
    Ok(())
}

/// Recursively copy `from` into `to`, returning (files, bytes) copied.
fn copy_tree(from: &std::path::Path, to: &std::path::Path) -> Result<(usize, u64)> {
    use std::io::ErrorKind;
    let mut files = 0usize;
    let mut bytes = 0u64;
    std::fs::create_dir_all(to).map_err(|e| {
        Fail::new(format!("สร้าง {} ไม่ได้", to.display()), e.to_string())
    })?;
    let entries = std::fs::read_dir(from).map_err(|e| {
        Fail::new(format!("อ่าน {} ไม่ได้", from.display()), e.to_string())
    })?;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => continue,
        };
        let target = to.join(entry.file_name());
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(_) => continue,
        };
        if kind.is_dir() {
            // Skip the downloaded binaries' cache: large and rebuildable.
            let (f, b) = copy_tree(&entry.path(), &target)?;
            files += f;
            bytes += b;
        } else if kind.is_file() {
            match std::fs::copy(entry.path(), &target) {
                Ok(size) => {
                    files += 1;
                    bytes += size;
                }
                Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                    ui::detail(&format!("ข้าม {} (ไม่มีสิทธิ์)", entry.path().display()));
                }
                Err(e) => {
                    return Err(Fail::new(
                        format!("คัดลอก {} ไม่ได้", entry.path().display()),
                        e.to_string(),
                    ));
                }
            }
        }
    }
    Ok((files, bytes))
}

/// `siboot export-cert`: sign in, then write this account's signing key and
/// its certificate as a `.p12` the user can take elsewhere. The key never
/// leaves the device except in this file, whose password the user chooses.
async fn export_certificate(args: &Args) -> Result<()> {
    ui::step(2, "Signing in to your Apple Account");
    let mut session = account::sign_in(args).await?;
    ui::done(&session.team);

    let out = args
        .out
        .clone()
        .unwrap_or_else(|| default_p12_path(&args.home));
    let path = save_p12(&mut session, &out).await?;
    ui::finish(
        "บันทึกใบรับรองแล้ว",
        &[
            "ไฟล์ .p12 มีกุญแจลงนามและใบรับรองของคุณ ป้องกันด้วยรหัสผ่านที่ตั้งไว้ — เก็บเป็นความลับ",
            "เปิดแอป Files เพื่อเอาไฟล์ไปใช้กับ ESign, Ksign, AltStore หรือ SideStore",
            &format!("ที่เก็บ: {path}"),
        ],
    );
    Ok(())
}

/// Where an exported `.p12` goes when `--out` is not given: the Minis shared
/// folder, which shows up in the Files app, so the file can actually be taken
/// out. Falls back to `~/.siboot` where that folder doesn't exist.
fn default_p12_path(home: &Path) -> PathBuf {
    let shared = Path::new("/var/minis/shared");
    if shared.is_dir() {
        shared.join("signing-certificate.p12")
    } else {
        home.join("signing-certificate.p12")
    }
}

/// Ask for a password, export the signed-in account's identity, and write it
/// with owner-only permissions. Shared by `export-cert` and the offer made
/// after an install.
async fn save_p12(session: &mut account::Session, out: &Path) -> Result<PathBuf> {
    let password = std::env::var("SIBOOT_P12_PASSWORD")
        .ok()
        .filter(|p| !p.is_empty())
        .or_else(|| {
            ui::ask_secret(
                "ตั้งรหัสผ่านสำหรับไฟล์ .p12",
                "รหัสผ่าน",
                "ใช้ป้องกันกุญแจส่วนตัวข้างใน",
                "Password for the .p12 (not shown): ",
            )
            .ok()
            .flatten()
        })
        .filter(|p| !p.is_empty())
        .ok_or_else(|| Fail::by_user("ไม่ได้ใส่รหัสผ่านสำหรับ .p12"))?;

    ui::activity("กำลังสร้างไฟล์ .p12");
    let bytes = session
        .sideloader
        .export_p12(&password)
        .await
        .map_err(|e| {
            let text = crate::error_text::report_text(&e);
            Fail::new(
                "ส่งออกใบรับรองไม่ได้ — ต้องลงนามแอปสำเร็จอย่างน้อยหนึ่งครั้งก่อน เพื่อให้ Apple ออกใบรับรองให้กุญแจนี้",
                text,
            )
        })?;

    std::fs::write(out, &bytes)
        .map_err(|e| Fail::new(format!("เขียน {} ไม่ได้", out.display()), e.to_string()))?;
    // Only the owner may read the private key.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(out, std::fs::Permissions::from_mode(0o600));
    }
    ui::ok(&format!("บันทึก {} ({:.1} KB)", out.display(), bytes.len() as f64 / 1024.0));
    Ok(out.to_path_buf())
}

/// Install one signed app and record it in the history. Shared by the first
/// `--ipa` and every extra one, so a multi-file run reports each the same way.
async fn install_and_record(
    args: &Args,
    signed: &sign::Signed,
    source_ipa: Option<&Path>,
) -> Result<()> {
    let pairing_path = args.pairing_path();
    let mut connection = tunnel::open(args.device, &pairing_path).await?;
    let uploaded = install::install(&mut connection, &signed.app_dir).await?;
    ui::ok(&format!("{} installed ({})", signed.name, signed.bundle_id));
    history::record(
        &args.home,
        history::Record {
            at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            name: signed.name.clone(),
            bundle_id: Some(signed.bundle_id.clone()),
            version: signed.version.clone(),
            ok: true,
        },
    );
    // Keep the source IPA so `siboot renew` can re-sign it later without the
    // user finding the file again. The name is the app's, so a later version
    // replaces it rather than piling up.
    if let Some(source) = source_ipa {
        if let Some(name) = kept_name(signed) {
            let kept_dir = args.home.join("kept");
            let _ = std::fs::create_dir_all(&kept_dir);
            let _ = std::fs::copy(source, kept_dir.join(name));
        }
    }
    ui::done(&format!("installed · {uploaded}"));
    Ok(())
}

/// Every IPA kept by an earlier install, newest name first, for `renew`.
fn kept_ipas(home: &Path) -> Result<Vec<String>> {
    let dir = home.join("kept");
    let mut paths: Vec<String> = match std::fs::read_dir(&dir) {
        Ok(entries) => entries
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "ipa"))
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    };
    paths.sort();
    if paths.is_empty() {
        return Err(Fail::new(
            "ไม่มี IPA ที่เก็บไว้ให้ต่ออายุ",
            format!("{} is empty", dir.display()),
        ));
    }
    Ok(paths)
}

/// The file name an app's kept IPA gets, e.g. `ESign-1.0.ipa`.
fn kept_name(signed: &sign::Signed) -> Option<String> {
    let safe: String = signed
        .name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    if safe.is_empty() {
        return None;
    }
    Some(match &signed.version {
        Some(v) => format!("{safe}-{v}.ipa"),
        None => format!("{safe}.ipa"),
    })
}

/// Which way `siboot backup` / `siboot restore` copy.
enum Direction {
    Backup,
    Restore,
}

/// Copy `~/.siboot` to `--out`, or a backup in `--out` back over it.
///
/// The point is moving to a new iPhone without pairing and signing in again:
/// the pairing file, the anisette identity and the sign-in token all live in
/// that folder. It therefore holds secrets, so a restore only writes files it
/// was given and never deletes anything already there.
fn copy_siboot(args: &Args, direction: Direction) -> Result<()> {
    let other = args
        .out
        .clone()
        .ok_or_else(|| Fail::by_user("ต้องระบุโฟลเดอร์ด้วย --out"))?;
    let (from, to, verb) = match direction {
        Direction::Backup => (&args.home, &other, "สำรองข้อมูลไปยัง"),
        Direction::Restore => (&other, &args.home, "กู้คืนจาก"),
    };
    if !from.is_dir() {
        return Err(Fail::new(
            format!("ไม่พบโฟลเดอร์ {}", from.display()),
            "nothing to copy".to_string(),
        ));
    }
    ui::activity(&format!("{verb} {}", to.display()));
    let (files, bytes) = copy_tree(from, to)?;
    ui::ok(&format!("คัดลอก {files} ไฟล์ ({:.1} KB)", bytes as f64 / 1024.0));
    ui::finish(
        match direction {
            Direction::Backup => "สำรองข้อมูลแล้ว",
            Direction::Restore => "กู้คืนแล้ว",
        },
        &[
            "โฟลเดอร์นี้มีการจับคู่และข้อมูลลงชื่อเข้าใช้ Apple — เก็บเป็นความลับ อย่าแชร์",
            "ย้ายไปเครื่องใหม่: คัดลอกโฟลเดอร์ไปวางใน Minis แล้วรัน siboot restore --out <โฟลเดอร์>",
        ],
    );
    Ok(())
}

/// Recursively copy `from` into `to`, returning (files, bytes) copied.
fn copy_tree(from: &std::path::Path, to: &std::path::Path) -> Result<(usize, u64)> {
    use std::io::ErrorKind;
    let mut files = 0usize;
    let mut bytes = 0u64;
    std::fs::create_dir_all(to).map_err(|e| {
        Fail::new(format!("สร้าง {} ไม่ได้", to.display()), e.to_string())
    })?;
    let entries = std::fs::read_dir(from).map_err(|e| {
        Fail::new(format!("อ่าน {} ไม่ได้", from.display()), e.to_string())
    })?;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => continue,
        };
        let target = to.join(entry.file_name());
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(_) => continue,
        };
        if kind.is_dir() {
            // Skip the downloaded binaries' cache: large and rebuildable.
            let (f, b) = copy_tree(&entry.path(), &target)?;
            files += f;
            bytes += b;
        } else if kind.is_file() {
            match std::fs::copy(entry.path(), &target) {
                Ok(size) => {
                    files += 1;
                    bytes += size;
                }
                Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                    ui::detail(&format!("ข้าม {} (ไม่มีสิทธิ์)", entry.path().display()));
                }
                Err(e) => {
                    return Err(Fail::new(
                        format!("คัดลอก {} ไม่ได้", entry.path().display()),
                        e.to_string(),
                    ));
                }
            }
        }
    }
    Ok((files, bytes))
}

/// `siboot export-cert`: sign in, then write this account's signing key and
/// its certificate as a `.p12` the user can take elsewhere. The key never
/// leaves the device except in this file, whose password the user chooses.
async fn export_certificate(args: &Args) -> Result<()> {
    ui::step(2, "Signing in to your Apple Account");
    let mut session = account::sign_in(args).await?;
    ui::done(&session.team);

    let out = args
        .out
        .clone()
        .unwrap_or_else(|| args.home.join("signing-certificate.p12"));
    let password = std::env::var("SIBOOT_P12_PASSWORD")
        .ok()
        .filter(|p| !p.is_empty())
        .or_else(|| {
            ui::ask_secret(
                "choose a password for the exported .p12",
                "Password",
                "it protects the private key inside",
                "Password for the .p12 (not shown): ",
            )
            .ok()
            .flatten()
        })
        .filter(|p| !p.is_empty())
        .ok_or_else(|| Fail::by_user("No password given for the .p12."))?;

    ui::activity("exporting the signing certificate");
    let bytes = session
        .sideloader
        .export_p12(&password)
        .await
        .map_err(|e| {
            let text = crate::error_text::report_text(&e);
            Fail::new(
                "Couldn't export this account's certificate. Sign in and sign an app once first, so Apple issues a certificate for this key.",
                text,
            )
        })?;

    std::fs::write(&out, &bytes)
        .map_err(|e| Fail::new(format!("Couldn't write {}.", out.display()), e.to_string()))?;
    // Only the owner may read the private key.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o600));
    }
    ui::ok(&format!("wrote {} ({} bytes)", out.display(), bytes.len()));
    ui::finish(
        "Certificate exported",
        &[
            "The .p12 holds your signing key and certificate, protected by the password you chose. Keep it private.",
            "It works with tools that accept a .p12 (AltStore, SideStore, ESign, Ksign and others).",
        ],
    );
    Ok(())
}

/// Step 4 of `siboot developer-mode`, through the open tunnel.
async fn developer_mode(args: &Args, connection: &mut tunnel::Connection) -> Result<()> {
    let request = if args.turn_on { devmode::Request::TurnOn } else { devmode::Request::Show };
    let confirm = || ui::confirm("turn it on now?", false);
    let outcome = devmode::run(connection, request, confirm).await?;
    let unlock = "Once you unlock it, tap Turn On.";
    match outcome {
        devmode::Outcome::AlreadyOn => {
            ui::done("already on");
            ui::finish("Developer Mode is already on", &["So nothing was sent."]);
        }
        devmode::Outcome::Shown => {
            ui::done("the switch now shows in Settings");
            ui::finish(
                "Developer Mode is in Settings",
                &[
                    "It now shows under Settings › Privacy & Security, near the bottom. Turn it \
                     on there; iOS restarts to finish.",
                    unlock,
                ],
            );
        }
        devmode::Outcome::ShownForPasscode => {
            ui::done("the switch now shows in Settings");
            ui::finish(
                "Developer Mode is in Settings",
                &[
                    "iOS turns Developer Mode on from here only while the iPhone has no passcode, \
                     so siboot showed it under Settings › Privacy & Security instead. Turn it on \
                     there; iOS restarts to finish.",
                    unlock,
                ],
            );
        }
        devmode::Outcome::TurningOn => {
            ui::done("set to turn on");
            ui::finish(
                "Developer Mode is turning on",
                &["This iPhone restarts now, and Minis stops with it.", unlock],
            );
        }
        devmode::Outcome::HungUp => {
            ui::done("the iPhone hung up, restarting");
            ui::finish(
                "This iPhone is restarting",
                &[
                    "It hung up right after the request, as it does when it restarts to turn \
                     Developer Mode on.",
                    unlock,
                    "If it doesn't restart, run siboot developer-mode again.",
                ],
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> Args {
        match parse_args(line.split_whitespace().map(String::from)).unwrap() {
            Parsed::Run(args) => args,
            _ => panic!("not a run"),
        }
    }

    #[test]
    fn only_known_installer_bundle_ids_receive_the_pairing() {
        assert!(receives_pairing("com.aelsign.app.ABCDE12345"));
        assert!(receives_pairing("com.frizzlem.sideinstaller.ABCDE12345"));
        assert!(!receives_pairing("com.example.otherapp.ABCDE12345"));
        assert!(!receives_pairing("com.aelsign.app"));
        assert!(!receives_pairing("com.aelsign.app.ABC"));
        assert!(!receives_pairing("com.aelsign.app.abcde12345"));
        assert!(!receives_pairing("com.aelsign.app.ABCDE12345.extra"));
    }
    #[test]
    fn defaults_run_everything_through_localdevvpn() {
        let args = parse("");
        assert_eq!(args.command, Command::All);
        assert_eq!(args.device.to_string(), "10.7.0.1:49152");
        assert!(args.pairing_path().ends_with(".siboot/rp_pairing_file.plist"));
    }

    #[test]
    fn commands_and_options_parse() {
        let args = parse("connect --device-ip 192.168.1.20 --port 50000 -v");
        assert_eq!(args.command, Command::Connect);
        assert_eq!(args.device.to_string(), "192.168.1.20:50000");
        assert!(args.verbose);
        assert_eq!(parse("check").command, Command::Check);
        assert!(parse("--plain").plain);
        assert!(!parse("").plain);
        assert_eq!(parse("--web").web, Some(true));
        assert_eq!(parse("developer-mode --web").web, Some(true));
        assert_eq!(parse("--terminal").web, Some(false));
        assert_eq!(parse("--plain").web, None);
        assert_eq!(parse("").web, None);
    }

    #[test]
    fn developer_mode_parses_with_or_without_turn_on() {
        let args = parse("developer-mode");
        assert_eq!(args.command, Command::DeveloperMode);
        assert!(!args.turn_on);
        assert!(parse("developer-mode --turn-on").turn_on);
        assert!(parse("--turn-on developer-mode -v").turn_on);
    }

    #[test]
    fn bad_input_is_refused() {
        for line in [
            "--device-ip",
            "--device-ip nope",
            "pair",
            "check connect",
            "developer-mode check",
            "--turn-on",
            "connect --turn-on",
            "--repair",
            "--advertiser minis",
        ] {
            assert!(parse_args(line.split_whitespace().map(String::from)).is_err(), "{line}");
        }
    }
}
