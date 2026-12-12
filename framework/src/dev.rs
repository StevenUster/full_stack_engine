//! The `cargo run --bin dev` development runner.
//!
//! Starts the active theme's dev server (Astro) and the backend with hot
//! reload, and stops both together. Every app had a byte-identical copy of
//! this apart from its own binary name, so it lives here now:
//!
//! ```ignore
//! // src/bin/dev.rs
//! fn main() -> std::io::Result<()> {
//!     full_stack_engine::dev::run(env!("CARGO_PKG_NAME"))
//! }
//! ```
//!
//! `env!("CARGO_PKG_NAME")` rather than a lookup: the framework cannot know
//! which crate called it, and hard-coding the name in a string is the thing
//! that goes stale when an app is renamed.
//!
//! The themes are the app's `themes/` folder (see [`crate::themes!`]). The
//! binary embeds every one of them, so every npm theme is installed and
//! built once if it never was; only the active theme's dev server runs.
//!
//! The backend's hot reload is built in: the app's own sources (`src/`,
//! `migrations/`, `locales/`, `modules/`, `.sqlx/`, `Cargo.toml`/`.lock`,
//! `fse.toml`, `.env`) are checked twice a second, and a change rebuilds the
//! binary and restarts it — the running server keeps serving until the new
//! build succeeds. Only those paths are read, so a many-gigabyte `target/`
//! or `node_modules/` costs nothing (`cargo watch`, used before, walked the
//! whole tree first and could take minutes to start).
//!
//! Requires `bun` on `PATH` for themes.

use std::collections::{BTreeMap, HashSet};
use std::io::{self, BufRead as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime};

/// How the dev runner starts the two halves of the app. [`Default`] reads
/// the layout from `fse.toml` (`[themes] dir`, default `themes`); override a
/// field only if the app keeps its themes elsewhere.
pub struct DevServer {
    /// The app's binary target, i.e. `env!("CARGO_PKG_NAME")`.
    pub bin: String,
    /// The app's themes folder, relative to the manifest.
    pub themes_dir: String,
    /// The theme dev server's port: the one `[themes] dev_server` in
    /// `fse.toml` names (default 4321) — what the backend proxies to. The
    /// theme's own config (`astro.config`) must listen there. Checked to be
    /// free at startup, and printed.
    pub theme_port: u16,
    /// How long to let the theme dev server boot before starting the backend.
    /// The backend proxies to it in dev, so starting first means the first
    /// page load misses.
    pub theme_startup: std::time::Duration,
}

impl Default for DevServer {
    fn default() -> Self {
        Self {
            bin: String::new(),
            themes_dir: fse_toml_themes()
                .and_then(|t| t.get("dir")?.as_str().map(str::to_string))
                .unwrap_or_else(|| "themes".to_string()),
            theme_port: fse_toml_themes()
                .and_then(|t| t.get("dev_server")?.as_str().and_then(url_port))
                .unwrap_or(4321),
            theme_startup: std::time::Duration::from_secs(2),
        }
    }
}

/// Starts both dev servers with the default layout and blocks until the
/// backend exits.
///
/// # Errors
///
/// Returns an error if `bun`/`cargo` cannot be started, if a theme's
/// install or build fails, if the active theme can't be told, or if `ENV` is
/// not `dev`.
pub fn run(bin: &str) -> io::Result<()> {
    DevServer {
        bin: bin.to_string(),
        ..DevServer::default()
    }
    .start()
}

/// One folder of the themes directory.
#[derive(Debug)]
struct LocalTheme {
    name: String,
    parent: Option<String>,
    dir: PathBuf,
    /// Has a `package.json`: built by npm, with a dev server.
    npm: bool,
}

impl DevServer {
    /// Starts both dev servers and blocks until the backend exits, then stops
    /// the theme server.
    ///
    /// # Errors
    ///
    /// See [`run`].
    ///
    /// # Panics
    ///
    /// Panics if the Ctrl-C handler cannot be installed, which means the
    /// process could not stop its children cleanly — better to fail now than
    /// to leave an orphaned dev server behind on every exit.
    pub fn start(&self) -> io::Result<()> {
        dotenvy::dotenv().ok();

        // Not a warning: with `ENV=prod` the backend serves the *built* theme
        // and ignores the dev server entirely, so everything would appear to
        // work while no edit showed up.
        let env_mode = std::env::var("ENV").unwrap_or_else(|_| "prod".to_string());
        if env_mode != "dev" {
            eprintln!("⚠️  ENV is not set to 'dev'. Please set ENV=dev in your .env file.");
            std::process::exit(1);
        }

        println!("🚀 Starting development servers...");

        let themes = local_themes(Path::new(&self.themes_dir))?;
        prepare(&themes)?;

        let configured = std::env::var("THEME")
            .ok()
            .filter(|t| !t.trim().is_empty())
            .or_else(|| {
                fse_toml_themes().and_then(|t| t.get("active")?.as_str().map(str::to_string))
            });
        let active = active_theme(&themes, configured.as_deref())?;
        let dev_theme = active
            .and_then(|name| themes.iter().find(|t| t.name == name))
            .filter(|t| t.npm);

        // Another app's dev server on the same ports would answer in this
        // app's place: the browser would show its pages (404s here, a login
        // that knows nobody), and its theme server would render this app's
        // templates. Refuse to start instead.
        let backend_port = std::env::var("PORT")
            .ok()
            .and_then(|p| p.trim().parse::<u16>().ok())
            .unwrap_or(crate::config::DEFAULT_PORT);
        let mut taken = Vec::new();
        if port_taken(backend_port) {
            taken.push(format!("{backend_port} (the backend: PORT in .env)"));
        }
        if dev_theme.is_some() && port_taken(self.theme_port) {
            taken.push(format!(
                "{} (the theme's dev server: [themes] dev_server in fse.toml, and the \
                 port in the theme's astro.config)",
                self.theme_port
            ));
        }
        if !taken.is_empty() {
            eprintln!(
                "❌ Already in use: {}.\n   Is another app's dev server (or this one) still \
                 running? Stop it — or give this app its own ports.",
                taken.join(", ")
            );
            std::process::exit(1);
        }

        let mut theme_child: Option<Child> = None;
        match dev_theme {
            Some(theme) => {
                println!(
                    "🎨 Starting the dev server of theme \"{}\" (Astro) on port {}...",
                    theme.name, self.theme_port
                );
                theme_child = Some(
                    Command::new("bun")
                        .arg("dev")
                        .current_dir(&theme.dir)
                        .stdout(Stdio::inherit())
                        .stderr(Stdio::inherit())
                        .spawn()?,
                );
                std::thread::sleep(self.theme_startup);
            }
            _ => println!(
                "🎨 The active theme ({}) has no dev server here — serving its built files.",
                active.unwrap_or("none")
            ),
        }

        println!("🦀 Starting the backend with hot reload...");
        // Ctrl-C reaches the whole foreground process group — the backend
        // and the theme server stop with it.
        ctrlc::set_handler(|| {
            println!("\n🛑 Stopping development servers...");
            std::process::exit(0);
        })
        .expect("Error setting Ctrl-C handler");

        // Returns only when cargo can't be run at all.
        let result = serve_with_reload(&self.bin);
        if let Some(mut theme_child) = theme_child {
            theme_child.kill()?;
            theme_child.wait()?;
        }
        result
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Backend hot reload
// ─────────────────────────────────────────────────────────────────────────────

/// How often the sources are checked.
const POLL: Duration = Duration::from_millis(500);
/// How long the sources must stay unchanged after a change before the
/// rebuild starts: an editor saving several files, or `fse migrate` writing
/// a migration and the query cache, is one rebuild, not five.
const SETTLE: Duration = Duration::from_millis(300);
/// What the backend is built and booted from, relative to the manifest
/// directory. Themes are not here — their dev server reloads them.
const WATCHED: &[&str] = &[
    "src",
    "migrations",
    "locales",
    "modules",
    ".sqlx",
    "build.rs",
    "Cargo.toml",
    "Cargo.lock",
    "fse.toml",
    ".env",
];
/// Folders never looked into, wherever they appear (a local module's own
/// build output or theme dependencies).
const SKIPPED_DIRS: &[&str] = &["target", "node_modules", "dist", ".astro", ".git"];

/// Every watched file with its modification time and size.
type Snapshot = BTreeMap<PathBuf, (Option<SystemTime>, u64)>;

fn snapshot(roots: &[&str]) -> Snapshot {
    let mut out = Snapshot::new();
    for root in roots {
        collect(Path::new(root), &mut out);
    }
    out
}

fn collect(path: &Path, out: &mut Snapshot) {
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    if meta.is_dir() {
        let skipped = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| SKIPPED_DIRS.contains(&n));
        if skipped {
            return;
        }
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                collect(&entry.path(), out);
            }
        }
    } else {
        out.insert(path.to_path_buf(), (meta.modified().ok(), meta.len()));
    }
}

/// Builds and runs the app's binary, and on every change of its sources
/// builds it again and — only when that build succeeds — replaces the
/// running server. A failed build leaves the last good one serving.
fn serve_with_reload(bin: &str) -> io::Result<()> {
    // Taken before the build: a file saved while it compiles still counts.
    let mut seen = snapshot(WATCHED);
    let mut server: Option<Child> = None;
    loop {
        match build(bin)? {
            Some(executable) => {
                if let Some(mut old) = server.take() {
                    // Frees the port for the new one; nothing to shut down
                    // gracefully in development.
                    let _ = old.kill();
                    let _ = old.wait();
                }
                server = Some(Command::new(&executable).stdin(Stdio::null()).spawn()?);
            }
            None if server.is_some() => {
                println!("❌ The build failed — the last good build keeps running. Fix it and save.");
            }
            None => println!("❌ The build failed. Fix it and save."),
        }
        seen = wait_for_change(&seen, &mut server)?;
        println!("🔄 Changes found — rebuilding...");
    }
}

/// Blocks until the sources differ from `seen` and have settled; returns
/// the new snapshot. Notices a backend that exited on its own.
fn wait_for_change(seen: &Snapshot, server: &mut Option<Child>) -> io::Result<Snapshot> {
    loop {
        std::thread::sleep(POLL);
        if let Some(child) = server.as_mut()
            && let Some(status) = child.try_wait()?
        {
            println!("⚠️  The backend exited ({status}) — save a change to start it again.");
            *server = None;
        }
        let mut now = snapshot(WATCHED);
        if now == *seen {
            continue;
        }
        loop {
            std::thread::sleep(SETTLE);
            let again = snapshot(WATCHED);
            if again == now {
                return Ok(now);
            }
            now = again;
        }
    }
}

/// `cargo build --bin <bin>` with the compiler's output shown as usual;
/// the binary's path when the build succeeded. The path comes from cargo's
/// own report, so `CARGO_TARGET_DIR` and profiles are respected.
fn build(bin: &str) -> io::Result<Option<PathBuf>> {
    let mut child = cargo_build(bin)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    let mut executable = None;
    if let Some(stdout) = child.stdout.take() {
        for line in io::BufReader::new(stdout).lines() {
            if let Some(path) = artifact_executable(&line?, bin) {
                executable = Some(path);
            }
        }
    }
    let built = child.wait()?.success();
    Ok(executable.filter(|_| built))
}

/// The `cargo build` the runner runs, without the variables `cargo run`
/// gave the runner about its own package.
///
/// The runner is started with `cargo run --bin dev`, which sets
/// `CARGO_MANIFEST_DIR`, `CARGO_PKG_NAME`, `CARGO_PKG_VERSION_*`, … on it.
/// A nested build must not see them: build scripts may watch them (`ring`
/// declares `rerun-if-env-changed=CARGO_MANIFEST_DIR`), so a nested build
/// that sees them set, following a `cargo run --bin dev` typed in a terminal
/// that doesn't, reruns that script and recompiles everything built on it —
/// `ring`, `rustls`, `reqwest`, `lettre`, … up to the app, a dozen crates
/// twice on every start. rustup's variables stay, so the nested build uses
/// the same toolchain.
fn cargo_build(bin: &str) -> Command {
    let mut command = Command::new("cargo");
    command.args([
        "build",
        "--bin",
        bin,
        "--message-format=json-render-diagnostics",
    ]);
    for (key, _) in std::env::vars_os() {
        let describes_a_package = key
            .to_str()
            .is_some_and(|k| k.starts_with("CARGO_PKG_") || k.starts_with("CARGO_MANIFEST_"));
        if describes_a_package {
            command.env_remove(key);
        }
    }
    command
}

/// The executable named by a cargo `compiler-artifact` message for `bin`.
fn artifact_executable(line: &str, bin: &str) -> Option<PathBuf> {
    let message: serde_json::Value = serde_json::from_str(line).ok()?;
    let is_bin = message["reason"] == "compiler-artifact"
        && message["target"]["name"] == bin
        && message["target"]["kind"]
            .as_array()
            .is_some_and(|kinds| kinds.iter().any(|k| k == "bin"));
    if !is_bin {
        return None;
    }
    message["executable"].as_str().map(PathBuf::from)
}

/// `[themes]` of `./fse.toml`, if there is one.
fn fse_toml_themes() -> Option<toml::Table> {
    let raw = std::fs::read_to_string("fse.toml").ok()?;
    let mut value: toml::Table = raw.parse().ok()?;
    match value.remove("themes")? {
        toml::Value::Table(table) => Some(table),
        _ => None,
    }
}

/// The port of a `http://host:port/...` URL — 80/443 when it names none.
fn url_port(url: &str) -> Option<u16> {
    let (scheme, rest) = url.split_once("://").unwrap_or(("http", url));
    let authority = rest.split('/').next()?;
    match authority.rsplit_once(':') {
        Some((_, port)) if !port.ends_with(']') => port.parse().ok(),
        _ => Some(if scheme == "https" { 443 } else { 80 }),
    }
}

/// Whether something already accepts connections on `port` of this machine,
/// over IPv4 or IPv6 — a dev server listening on `::1` only (Astro's
/// default) wouldn't stop a bind to `127.0.0.1`, but would still answer
/// `localhost`.
fn port_taken(port: u16) -> bool {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
    [
        SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
    ]
    .iter()
    .any(|addr| TcpStream::connect_timeout(addr, Duration::from_millis(300)).is_ok())
}

/// Every theme folder of `dir` (name order), read from its own `theme.json`.
fn local_themes(dir: &Path) -> io::Result<Vec<LocalTheme>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .map(|e| e.path())
        .collect();
    dirs.sort();
    let mut themes = Vec::new();
    for dir in dirs {
        let Ok(raw) = std::fs::read(dir.join(crate::themes::MANIFEST_FILE)) else {
            continue;
        };
        let manifest: crate::themes::ThemeManifest = serde_json::from_slice(&raw).map_err(|e| {
            io::Error::other(format!("{}/theme.json is invalid: {e}", dir.display()))
        })?;
        themes.push(LocalTheme {
            name: manifest.name,
            parent: manifest.parent,
            npm: dir.join("package.json").is_file(),
            dir,
        });
    }
    Ok(themes)
}

/// Installs every npm theme that has no `node_modules`, then builds every
/// one without a built `dist/` — the binary embeds all of them. Installs
/// come first because a child's build reads its local parent's sources (and
/// their dependencies); builds go parent first, so a broken parent fails
/// before the children that build its pages.
fn prepare(themes: &[LocalTheme]) -> io::Result<()> {
    for theme in themes.iter().filter(|t| t.npm) {
        if !theme.dir.join("node_modules").exists() {
            println!(
                "📦 Installing the dependencies of theme \"{}\"...",
                theme.name
            );
            status(Command::new("bun").arg("install").current_dir(&theme.dir))?;
        }
    }
    for theme in parents_first(themes) {
        if theme.npm && !theme.dir.join("dist").join("theme.json").exists() {
            println!("🎨 Building theme \"{}\" once...", theme.name);
            status(
                Command::new("bun")
                    .args(["run", "build"])
                    .current_dir(&theme.dir),
            )?;
            // The app was compiled with this theme as an unbuilt stub, which
            // tracks only its `theme.json`: touching it makes the backend's
            // next build embed `dist/`.
            std::fs::File::options()
                .append(true)
                .open(theme.dir.join(crate::themes::MANIFEST_FILE))?
                .set_modified(std::time::SystemTime::now())?;
        }
    }
    Ok(())
}

/// `themes` ordered so a local parent comes before its children.
fn parents_first(themes: &[LocalTheme]) -> Vec<&LocalTheme> {
    let mut done: HashSet<&str> = HashSet::new();
    let mut out = Vec::new();
    while out.len() < themes.len() {
        let before = out.len();
        for theme in themes {
            let ready = theme
                .parent
                .as_deref()
                .is_none_or(|p| done.contains(p) || !themes.iter().any(|t| t.name == p));
            if ready && !done.contains(theme.name.as_str()) {
                done.insert(&theme.name);
                out.push(theme);
            }
        }
        if out.len() == before {
            // A cycle: boot reports it properly; just build the rest.
            out.extend(themes.iter().filter(|t| !done.contains(t.name.as_str())));
            break;
        }
    }
    out
}

/// The active theme's name: `configured` (THEME, then `[themes] active`),
/// else the one local theme no other local theme extends.
fn active_theme<'a>(
    themes: &'a [LocalTheme],
    configured: Option<&'a str>,
) -> io::Result<Option<&'a str>> {
    if let Some(name) = configured {
        return Ok(Some(name));
    }
    let leaves: Vec<&str> = themes
        .iter()
        .filter(|t| {
            !themes
                .iter()
                .any(|o| o.parent.as_deref() == Some(t.name.as_str()))
        })
        .map(|t| t.name.as_str())
        .collect();
    match leaves.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(one)),
        many => Err(io::Error::other(format!(
            "several themes could be the active one ({}) — set [themes] active in fse.toml",
            many.join(", ")
        ))),
    }
}

fn status(cmd: &mut Command) -> io::Result<()> {
    if cmd.status()?.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("{cmd:?} failed")))
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Mail preview
// ─────────────────────────────────────────────────────────────────────────────

/// Renders one email template the way the running app would, and optionally
/// sends it.
///
/// Every app had a `bin/test_email.rs` that was four fifths framework: read
/// `.env`, validate the config, layer the framework's locale files under the
/// app's, load the theme stack, render, send. Only the template list and its
/// sample data are the app's, and those stay in the app.
///
/// With `to` set to `None` the rendered HTML is returned and nothing is sent,
/// which is the fast loop while writing a template.
///
/// `build` receives the resolved translations and the app's base URL, and
/// returns the subject and the render context — both in one closure because
/// the subject usually comes out of the same translation tree.
///
/// ```ignore
/// // src/bin/test_email.rs
/// #[actix_web::main]
/// async fn main() -> Result<(), String> {
///     let html = full_stack_engine::dev::preview_mail(
///         myapp::themes(), "de", Some(&myapp::LOCALES_DIR), "emails/verify",
///         |t, base_url| (
///             t["verify_email"]["subject"].as_str().unwrap_or("").to_string(),
///             serde_json::json!({ "t": t, "verify_url": format!("{base_url}/verify") }),
///         ),
///         std::env::args().nth(1).as_deref(),
///     ).await?;
///     println!("{html}");
///     Ok(())
/// }
/// ```
///
/// # Errors
///
/// Returns the problem as a string: an invalid configuration (every problem at
/// once, as at boot), a theme that does not resolve, a template that does not
/// render, or an SMTP failure.
pub async fn preview_mail(
    themes: impl Into<crate::themes::ThemeSet>,
    lang: &str,
    locales: Option<&'static include_dir::Dir<'static>>,
    template: &str,
    build: impl FnOnce(&serde_json::Value, &str) -> (String, serde_json::Value),
    to: Option<&str>,
) -> Result<String, String> {
    dotenvy::dotenv().ok();

    // The same validated read the server does, so a broken `SMTP_HOST` is
    // reported here exactly as it would be at boot rather than as a confusing
    // send failure.
    let config = crate::config::Config::from_env().map_err(|e| e.to_string())?;

    // Same layering as the app: framework base translations < app files.
    let translations = crate::i18n::resolve_locales(crate::i18n::build_locales(&[], locales), lang)
        .remove(lang)
        .unwrap_or_default();

    // The strict loader: a broken template is an error here, not a skipped
    // page as it would be at boot.
    let tera = crate::testing::load_themes_localized(themes, lang, config.currency.as_deref())?;

    let base_url = config.base_url();
    let (subject, context) = build(&translations, &base_url);
    let mut ctx = tera::Context::from_serialize(&context).map_err(|e| e.to_string())?;
    ctx.insert("base_url", &base_url);

    let html = tera
        .render(template, &ctx)
        .map_err(|e| format!("rendering {template}: {}", error_chain(&e)))?;

    if let Some(to) = to {
        crate::mail::send_mail(&config, to, &subject, &html)
            .await
            .map_err(|e| format!("sending to {to}: {e}"))?;
        println!("Sent `{template}` to {to}");
    }

    Ok(html)
}

fn error_chain(err: &tera::Error) -> String {
    use std::fmt::Write as _;
    let mut msg = err.to_string();
    let mut source = std::error::Error::source(err);
    while let Some(cause) = source {
        let _ = write!(msg, "\n  caused by: {cause}");
        source = cause.source();
    }
    msg
}

#[cfg(test)]
mod tests {
    use super::*;

    fn theme(name: &str, parent: Option<&str>) -> LocalTheme {
        LocalTheme {
            name: name.to_string(),
            parent: parent.map(str::to_string),
            dir: PathBuf::from(name),
            npm: true,
        }
    }

    #[test]
    fn the_active_theme_is_configured_or_the_only_local_leaf() {
        let themes = [
            theme("dark", Some("app")),
            theme("app", Some("fse-theme-default")),
        ];
        assert_eq!(active_theme(&themes, None).unwrap(), Some("dark"));
        assert_eq!(active_theme(&themes, Some("app")).unwrap(), Some("app"));
        assert_eq!(active_theme(&[], None).unwrap(), None);
        let two = [theme("a", None), theme("b", None)];
        assert!(active_theme(&two, None).is_err());
    }

    #[test]
    fn the_binary_comes_from_cargos_artifact_message() {
        let artifact = r#"{"reason":"compiler-artifact","target":{"kind":["bin"],"name":"my-app"},"executable":"/x/target/debug/my-app"}"#;
        assert_eq!(
            artifact_executable(artifact, "my-app"),
            Some(PathBuf::from("/x/target/debug/my-app"))
        );
        // The library of the same crate, another binary, other messages.
        let lib = r#"{"reason":"compiler-artifact","target":{"kind":["lib"],"name":"my-app"},"executable":null}"#;
        let dev = r#"{"reason":"compiler-artifact","target":{"kind":["bin"],"name":"dev"},"executable":"/x/dev"}"#;
        for other in [lib, dev, r#"{"reason":"build-finished","success":true}"#, "not json"] {
            assert_eq!(artifact_executable(other, "my-app"), None, "{other}");
        }
    }

    /// `cargo test` sets the same package variables on this test binary as
    /// `cargo run` sets on the runner.
    #[test]
    fn the_nested_build_does_not_inherit_the_runners_package() {
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        let command = cargo_build("my-app");
        let removed: Vec<&str> = command
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .filter_map(|(key, _)| key.to_str())
            .collect();
        for key in [
            "CARGO_MANIFEST_DIR",
            "CARGO_PKG_NAME",
            "CARGO_PKG_VERSION_MAJOR",
        ] {
            assert!(removed.contains(&key), "{key} reaches the nested build");
        }
        for key in &removed {
            assert!(
                key.starts_with("CARGO_PKG_") || key.starts_with("CARGO_MANIFEST_"),
                "{key} is removed"
            );
        }
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(args[..3], ["build", "--bin", "my-app"]);
    }

    #[test]
    fn the_watcher_sees_changes_and_skips_build_output() {
        let dir = std::env::temp_dir().join(format!("fse-dev-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src/target")).unwrap();
        std::fs::create_dir_all(dir.join("src/node_modules")).unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(dir.join("src/target/x"), "build output").unwrap();
        std::fs::write(dir.join("src/node_modules/y"), "dependency").unwrap();
        let root = dir.join("src");
        let roots = [root.to_str().unwrap()];

        let before = snapshot(&roots);
        assert_eq!(before.len(), 1, "{before:?}");
        std::fs::write(dir.join("src/target/x"), "more build output").unwrap();
        assert_eq!(snapshot(&roots), before);
        std::fs::write(dir.join("src/lib.rs"), "").unwrap();
        assert_ne!(snapshot(&roots), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_theme_port_comes_from_the_dev_server_url() {
        assert_eq!(url_port("http://localhost:4322"), Some(4322));
        assert_eq!(url_port("http://localhost:4322/"), Some(4322));
        assert_eq!(url_port("http://[::1]:5000/x"), Some(5000));
        assert_eq!(url_port("http://localhost"), Some(80));
        assert_eq!(url_port("https://themes.example"), Some(443));
        assert_eq!(url_port("http://localhost:nope"), None);
    }

    #[test]
    fn a_port_someone_listens_on_is_taken() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(port_taken(port));
        drop(listener);
        assert!(!port_taken(port));
    }

    #[test]
    fn local_parents_build_first() {
        let themes = [
            theme("a-dark", Some("b-app")),
            theme("b-app", Some("fse-theme-default")),
            theme("c-other", None),
        ];
        let order: Vec<&str> = parents_first(&themes)
            .iter()
            .map(|t| t.name.as_str())
            .collect();
        assert_eq!(order, ["b-app", "c-other", "a-dark"]);
    }
}
