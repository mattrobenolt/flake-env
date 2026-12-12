//! flake-env: a cached devShell for direnv, flake-only.
//!
//! The direnvrc shim evaluates the shell code this binary prints, which is how
//! direnv receives an environment. Everything nix-direnv does in shell happens
//! here: the profile hash, the mtime scan, the reload helper, the watch blob,
//! gcroot registration and the environment cache.
//!
//! The watch list is re-encoded in the format the calling tool expects: direnv's
//! base64(zlib(JSON)) blob, or zirenv's plain path list. Nothing here needs a
//! `direnv` binary to run.
//!
//! Processes remain only where nix is required: `nix print-dev-env` for an
//! environment that is not cached, `nix flake archive` when an input is
//! missing from the store, and `nix build --out-link` if the daemon refuses a
//! root.

use std::collections::HashMap;
use std::env;
use std::error::Error;
use std::fmt::Write;
use std::fs;
use std::io::{BufRead as _, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Instant;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE;
use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use nix_derivation::hash::{CAHash, NixHash};
use nix_derivation::store_path::{StoreDir, StorePath};
use nix_flake_lock::{LockFile, NodeKind};
use sha1::{Digest, Sha1};
use sha2::{Digest as _, Sha256};

/// Print a diagnostic when `FLAKE_ENV_DEBUG` is set.
macro_rules! debug {
    ($($arg:tt)*) => {
        if std::env::var_os("FLAKE_ENV_DEBUG").is_some() {
            eprintln!("flake-env: {}", format_args!($($arg)*));
        }
    };
}

/// The line `nix print-dev-env` emits for its scratch directory. nix-direnv
/// creates that directory and deletes it again on every import, two processes
/// for a directory that never outlives the evaluation. Pin it instead.
const MKTEMP_LINE: &str = r#"export NIX_BUILD_TOP="$(mktemp -d -t nix-shell.XXXXXX)""#;

/// Variables that `nix print-dev-env` sets for its own use. They must not
/// leak into the shell.
const RESTORED: [&str; 6] = [
    "NIX_BUILD_TOP",
    "TMP",
    "TMPDIR",
    "TEMP",
    "TEMPDIR",
    "terminfo",
];

const USAGE: &str = "\
usage: flake-env [FLAKE [NIX-ARGS]...]

Evaluate FLAKE (default `.`) and print the shell code that direnv or zirenv
evals to activate its devShell. Extra arguments are passed to
`nix print-dev-env`.

options:
  -h, --help     print this help and exit
  -V, --version  print the version and exit
";

/// What the command line asked for. Anything that is not a flag selects the
/// flake, so `flake-env --help` never looks at the current directory.
#[derive(Debug, PartialEq, Eq)]
enum Invocation {
    Help,
    Version,
    Build { expr: String },
}

fn invocation(args: &[String]) -> Result<Invocation, String> {
    match args.first().map(String::as_str) {
        None => Ok(Invocation::Build { expr: ".".into() }),
        Some("-h" | "--help") => Ok(Invocation::Help),
        Some("-V" | "--version") => Ok(Invocation::Version),
        Some(option) if option.starts_with('-') => {
            Err(format!("unknown option `{option}` (try --help)"))
        }
        Some(expr) => Ok(Invocation::Build { expr: expr.into() }),
    }
}

/// Merge the devShell's `XDG_DATA_DIRS` with the one that was there before,
/// deduplicated. Generated instead of computed because the new value only
/// exists after the cached environment has been evaluated.
const XDG_MERGE: &str = r#"__fe_xdg_new=$XDG_DATA_DIRS
XDG_DATA_DIRS=
__fe_ifs=$IFS
IFS=:
for __fe_d in $__fe_xdg_new${__fe_xdg_old:+:$__fe_xdg_old}; do
  __fe_d=${__fe_d%/}
  case :$XDG_DATA_DIRS: in
    *:$__fe_d:*) continue ;;
  esac
  XDG_DATA_DIRS=$XDG_DATA_DIRS${XDG_DATA_DIRS:+:}$__fe_d
done
IFS=$__fe_ifs
export XDG_DATA_DIRS
unset __fe_xdg_old __fe_xdg_new __fe_d __fe_ifs
"#;

/// Set `FLAKE_ENV_TIMING=1` to print phase timings to stderr.
struct Timings {
    enabled: bool,
    start: Instant,
    last: Instant,
}

impl Timings {
    fn start() -> Self {
        let now = Instant::now();
        Self {
            enabled: env::var_os("FLAKE_ENV_TIMING").is_some(),
            start: now,
            last: now,
        }
    }

    fn mark(&mut self, label: &str) {
        if !self.enabled {
            return;
        }
        let now = Instant::now();
        eprintln!(
            "flake-env: {:>7.0}us +{:>7.0}us {label}",
            (now - self.start).as_secs_f64() * 1e6,
            (now - self.last).as_secs_f64() * 1e6
        );
        self.last = now;
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(script) => {
            print!("{script}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("flake-env: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<String, Box<dyn Error>> {
    let args: Vec<String> = env::args().skip(1).collect();
    let expr = match invocation(&args)? {
        Invocation::Help => return Ok(USAGE.to_owned()),
        // The nix package injects the flake revision; a local `cargo build`
        // falls back to the crate version.
        Invocation::Version => {
            let version = option_env!("FLAKE_ENV_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"));
            return Ok(format!("flake-env {version}\n"));
        }
        Invocation::Build { expr } => expr,
    };
    let expr = expr.as_str();

    let flake_uri = expr.split('#').next().unwrap_or(expr);
    let flake_dir = PathBuf::from(flake_uri.strip_prefix("path:").unwrap_or(flake_uri));

    let mut t = Timings::start();
    let dir = layout_dir();
    fs::create_dir_all(dir.join("bin"))?;
    install_reload(&dir)?;
    t.mark("setup");

    let hash = sha1_hex(format!("{expr}\n").as_bytes());
    let profile = dir.join(format!("flake-profile-{hash}"));
    let rc = dir.join(format!("flake-profile-{hash}.rc"));
    let sidecar = dir.join(format!("flake-profile-{hash}.watch"));

    // A flake path is relative to the invocation; use absolute paths so the
    // cache key can name files inside the flake by their relative path.
    let flake_abs = absolute_lexical(&flake_dir);
    let mut fixed = vec![
        PathBuf::from(env::var("HOME").unwrap_or_default()).join(".direnvrc"),
        PathBuf::from(env::var("HOME").unwrap_or_default()).join(".config/direnv/direnvrc"),
    ];
    if flake_abs.is_dir() {
        for name in ["flake.nix", "flake.lock", "devshell.toml"] {
            fixed.push(flake_abs.join(name));
        }
    }
    fixed.sort();
    fixed.dedup();

    // The imported files come from the last evaluation. Without the sidecar (a
    // fresh checkout, or a layout directory someone deleted) the fixed list
    // still names the inputs, and the value cache validates the rest.
    let watched = merge_watch(&fixed, &read_watch_list(&sidecar));
    let have_sidecar = sidecar.is_file();

    let fresh = !force_reload() && have_sidecar && is_fresh(&rc, &profile, &watched);
    let rc = if fresh {
        rc
    } else if restore_cached(expr, &fixed, &flake_abs, &dir, &profile, &rc, &sidecar) {
        // Same flake contents seen before, in this project or elsewhere. The
        // environment is already in the store, so nix has nothing to add.
        t.mark("cache hit");
        rc
    } else {
        let out = renew(&dir, &profile, &rc, &args, &flake_abs, flake_uri, &mut t);
        t.mark("renew");
        match out? {
            Some(renewed) => {
                store_cached(expr, &fixed, &flake_abs, &renewed);
                renewed.rc
            }
            // Evaluation failed and the previous environment is in use. Do not
            // cache it under the broken flake's contents.
            None => rc,
        }
    };

    // A renew and a restore both write the sidecar; re-read it for the watch
    // blob so the shell sees the same imported files the next check uses.
    let watched = merge_watch(&fixed, &read_watch_list(&sidecar));

    // Register the watches the shell uses to decide that this environment is
    // stale. After the rebuild, not before: the rc file is one of the watches
    // and rewriting it would immediately mark the environment stale again.
    // Encoding it here avoids a `direnv watch` process on every load and, on a
    // zirenv-only machine, avoids needing a `direnv` binary at all.
    let mut out = String::new();
    if let Some(value) = watch_entries(&watched, &rc) {
        out.push_str(&format!("export DIRENV_WATCHES={}\n", shell_quote(&value)));
    }
    t.mark("watch");
    out.push_str(&import_script(&rc, &dir)?);
    t.mark("import+emit");
    Ok(out)
}

fn layout_dir() -> PathBuf {
    match env::var("direnv_layout_dir") {
        Ok(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => env::current_dir().unwrap_or_default().join(".direnv"),
    }
}

fn force_reload() -> bool {
    env::var("_nix_direnv_force_reload")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
}

fn is_fresh(rc: &Path, profile: &Path, watched: &[PathBuf]) -> bool {
    let Ok(rc_meta) = fs::metadata(rc) else {
        return false;
    };
    // A dangling profile link means the store path was collected.
    if fs::metadata(profile).is_err() {
        return false;
    }
    let Ok(rc_time) = rc_meta.modified() else {
        return false;
    };
    for file in watched {
        // A file that is not there cannot be newer than the cache.
        let Ok(modified) = fs::metadata(file).and_then(|meta| meta.modified()) else {
            continue;
        };
        if modified > rc_time {
            return false;
        }
    }
    true
}

/// What a rebuild produced, in the form the shared cache stores.
struct Renewed {
    rc: PathBuf,
    text: String,
    env_path: PathBuf,
    inputs: Vec<PathBuf>,
    /// Files the evaluation parsed, mapped back to the flake's worktree.
    watch: Vec<PathBuf>,
}

fn renew(
    dir: &Path,
    profile: &Path,
    rc: &Path,
    args: &[String],
    flake_dir: &Path,
    flake_uri: &str,
    t: &mut Timings,
) -> Result<Option<Renewed>, Box<dyn Error>> {
    let tmp = dir.join(format!("flake-tmp-profile.{}", std::process::id()));

    // Opening a daemon connection costs ~14ms of store setup. Start it before
    // the evaluation so it overlaps with it.
    let daemon = std::thread::spawn(Daemon::connect);

    let output = {
        let mut child = nix()
            .args(["print-dev-env", "-v", "--profile"])
            .arg(&tmp)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stderr = child.stderr.take().expect("piped stderr");
        let trace = std::thread::spawn(move || {
            let mut files = Vec::new();
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if let Some(path) = line
                    .strip_prefix("evaluating file '")
                    .and_then(|rest| rest.strip_suffix('\''))
                {
                    files.push(PathBuf::from(path));
                } else {
                    // Keep warnings and build progress; drop the file trace.
                    eprintln!("{line}");
                }
            }
            files
        });
        let output = child.wait_with_output()?;
        (output, trace.join().unwrap_or_default())
    };
    let (output, trace) = output;

    t.mark("print-dev-env");
    if !output.status.success() {
        let _ = fs::remove_file(&tmp);
        // A broken flake should not take the working environment with it.
        if rc.exists() {
            eprintln!("flake-env: devShell evaluation failed, keeping the previous environment");
            return Ok(None);
        }
        return Err("nix print-dev-env failed".into());
    }

    let watch = trace_watch_files(&trace, flake_dir);
    // With a warm Nix evaluation cache, Nix can answer the flake without
    // re-parsing everything it imports, so the trace may name only `flake.nix`.
    // A small scan fills the gap; a tree too large to scan keeps the trace.
    let fixed_names = ["flake.nix", "flake.lock", "devshell.toml"];
    let only_fixed = watch.iter().all(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| fixed_names.contains(&name))
    });
    let watch = if only_fixed {
        let scanned = scan_nix_files(flake_dir, 64);
        if scanned.is_empty() {
            watch
        } else {
            merge_watch(&scanned, &watch)
        }
    } else {
        watch
    };

    let text = format!(
        "{}\n",
        pin_build_top(
            String::from_utf8(output.stdout)?.trim_end_matches('\n'),
            dir,
        )?
    );
    clean_gcroots(dir)?;
    fs::write(rc, &text)?;
    write_watch_list(&rc.with_extension("watch"), &watch)?;
    t.mark("write rc");

    // `--profile` leaves a chain of relative links; the root has to point at
    // the store path itself, or it dangles when the temporary links go.
    let env_path = fs::canonicalize(&tmp)
        .map_err(|err| format!("print-dev-env left no profile at {}: {err}", tmp.display()))?;
    let mut pairs = vec![(profile.to_path_buf(), env_path.clone())];
    pairs.extend(input_pairs(dir, flake_dir, flake_uri)?);
    let inputs = pairs[1..]
        .iter()
        .map(|(_, target)| target.clone())
        .collect();
    t.mark("input paths");

    root(daemon, &pairs);
    t.mark("roots");

    remove_prefixed(dir, &["flake-tmp-profile"])?;
    Ok(Some(Renewed {
        rc: rc.to_path_buf(),
        text,
        env_path,
        inputs,
        watch,
    }))
}

/// A bounded recursive scan for `.nix` files, used only when the `-v` trace
/// cannot name the imports. Returns empty when the tree exceeds `cap`, so a
/// large repository does not put hundreds of paths in the watch list.
fn scan_nix_files(root: &Path, cap: usize) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>, cap: usize) -> bool {
        let Ok(entries) = fs::read_dir(dir) else {
            return true;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if matches!(
                name.as_ref(),
                ".git" | ".direnv" | "target" | "node_modules" | "result"
            ) {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if file_type.is_dir() {
                if !walk(&path, out, cap) {
                    return false;
                }
            } else if file_type.is_file()
                && path.extension().and_then(|ext| ext.to_str()) == Some("nix")
            {
                if out.len() >= cap {
                    return false;
                }
                out.push(path);
            }
        }
        true
    }

    let mut out = Vec::new();
    if !walk(root, &mut out, cap) {
        return Vec::new();
    }
    out.sort();
    out.dedup();
    out
}

/// Map the files Nix parsed back to the flake's worktree. `-v` names the
/// source root's copy in the store when the tree is clean; the copy's
/// `flake.nix` gives it away.
fn trace_watch_files(trace: &[PathBuf], flake_dir: &Path) -> Vec<PathBuf> {
    let flake_dir = fs::canonicalize(flake_dir).unwrap_or_else(|_| absolute_lexical(flake_dir));
    let root_flake = fs::read(flake_dir.join("flake.nix")).ok();
    let mut roots: HashMap<PathBuf, bool> = HashMap::new();
    let mut out = Vec::new();
    for path in trace {
        let path = fs::canonicalize(path).unwrap_or_else(|_| absolute_lexical(path));
        if let Ok(relative) = path.strip_prefix(&flake_dir) {
            if relative.extension().and_then(|ext| ext.to_str()) == Some("nix") {
                out.push(path);
            }
            continue;
        }
        let Ok(relative) = path.strip_prefix("/nix/store") else {
            continue;
        };
        let mut components = relative.components();
        let Some(root_name) = components.next() else {
            continue;
        };
        let root = Path::new("/nix/store").join(root_name);
        let relative: PathBuf = components.collect();
        if relative.extension().and_then(|ext| ext.to_str()) != Some("nix") {
            continue;
        }
        let is_root = *roots.entry(root.clone()).or_insert_with(|| {
            let Some(root_flake) = root_flake.as_deref() else {
                return false;
            };
            fs::read(root.join("flake.nix"))
                .map(|copy| copy == root_flake)
                .unwrap_or(false)
        });
        if is_root {
            out.push(flake_dir.join(relative));
        }
    }
    out.sort();
    out.dedup();
    out.retain(|path| path.is_file());
    out
}

/// Replace the scratch-directory line so the cached environment no longer
/// creates and deletes a directory on every import.
fn pin_build_top(text: &str, dir: &Path) -> Result<String, Box<dyn Error>> {
    if !text.contains(MKTEMP_LINE) {
        return Ok(text.to_owned());
    }
    let stable = dir.join("nix-shell-tmp");
    fs::create_dir_all(&stable)?;
    let line = format!(
        "export NIX_BUILD_TOP={}",
        shell_quote(&stable.to_string_lossy())
    );
    let mut out = String::with_capacity(text.len() + line.len());
    for (index, source) in text.lines().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        if source == MKTEMP_LINE {
            out.push_str(&line);
        } else {
            out.push_str(source);
        }
    }
    Ok(out)
}

/// Remove a file, symlink or directory. `is_dir` follows symlinks, which sent
/// the profile links to `remove_dir_all` and left them behind.
fn remove_path(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    let _ = if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
}

fn remove_prefixed(dir: &Path, prefixes: &[&str]) -> Result<(), Box<dyn Error>> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if prefixes.iter().any(|prefix| name.starts_with(prefix)) {
            remove_path(&entry.path());
        }
    }
    Ok(())
}

fn clean_gcroots(dir: &Path) -> Result<(), Box<dyn Error>> {
    let _ = fs::remove_dir_all(dir.join("flake-inputs"));
    remove_prefixed(dir, &["flake-profile", "nix-profile"])
}

/// Link path and store path for each input, as `.direnv/flake-inputs/<name>`.
fn link_pairs(inputs: &Path, paths: &[PathBuf]) -> Vec<(PathBuf, PathBuf)> {
    paths
        .iter()
        .map(|path| {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            (inputs.join(name), path.clone())
        })
        .collect()
}

/// The gcroot links for the flake's inputs: `.direnv/flake-inputs/<name>`
/// paired with the store path it keeps alive.
fn input_pairs(
    dir: &Path,
    flake_dir: &Path,
    flake_uri: &str,
) -> Result<Vec<(PathBuf, PathBuf)>, Box<dyn Error>> {
    let inputs = dir.join("flake-inputs");
    fs::create_dir_all(&inputs)?;

    let computed = input_store_paths(&flake_dir.join("flake.lock"));
    match &computed {
        Ok(paths) => {
            for path in paths {
                debug!("input {} exists={}", path.display(), path.exists());
            }
        }
        Err(err) => debug!("lock not usable: {err}"),
    }
    let store_paths = match computed {
        Ok(paths) if !paths.is_empty() && paths.iter().all(|path| path.exists()) => paths,
        // Something the lock describes is not in the store yet. Fall back to
        // nix, which can fetch it.
        _ => archive_store_paths(flake_dir, flake_uri)?,
    };

    Ok(link_pairs(&inputs, &store_paths))
}

fn archive_store_paths(flake_dir: &Path, flake_uri: &str) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let json = flake_archive(flake_dir, flake_uri)?;
    let mut paths = Vec::new();
    let mut rest = json.as_str();
    while let Some(start) = rest.find("/nix/store/") {
        let tail = &rest[start..];
        let end = tail.find('"').unwrap_or(tail.len());
        paths.push(PathBuf::from(&tail[..end]));
        rest = &tail[end..];
    }
    Ok(paths)
}

fn archive_command(target: &str) -> Command {
    let mut cmd = nix();
    cmd.args([
        "flake",
        "archive",
        "--json",
        "--no-write-lock-file",
        "--",
        target,
    ]);
    cmd
}

fn flake_archive(flake_dir: &Path, flake_uri: &str) -> Result<String, Box<dyn Error>> {
    // Fallback for inputs that cannot be resolved from the lock file. The
    // call re-ingests every input, which costs seconds on a first run.
    let path_form = flake_dir.to_string_lossy();
    if path_form.starts_with('.') || path_form.starts_with('/') {
        // Archive a copy that holds only the two files that determine the
        // inputs, so the whole tree is not copied into the store.
        let copy = env::temp_dir().join(format!("flake-env.{}", std::process::id()));
        fs::create_dir_all(&copy)?;
        for name in ["flake.nix", "flake.lock"] {
            let source = flake_dir.join(name);
            if source.is_file() {
                fs::copy(&source, copy.join(name))?;
            }
        }
        let output = archive_command("path:.").current_dir(&copy).output();
        let _ = fs::remove_dir_all(&copy);
        if let Ok(output) = output
            && output.status.success()
        {
            return Ok(String::from_utf8(output.stdout)?);
        }
    }

    let output = archive_command(flake_uri).output()?;
    if !output.status.success() {
        return Err("nix flake archive failed".into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

/// Store paths of the flake's inputs, computed from `flake.lock`.
///
/// `nix flake archive` re-ingests every input to produce exactly this list:
/// seconds of CPU on a first run, and a fork on every rebuild. The lock
/// already carries each input's NAR hash, and a source path is a hash of
/// that hash, so the paths come out of arithmetic instead.
fn input_store_paths(lock_path: &Path) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let bytes = fs::read(lock_path)?;
    let lock = LockFile::parse(&bytes)?;
    let store = StoreDir::default();
    let mut paths = Vec::new();
    for (_, node) in lock.nodes() {
        let NodeKind::Locked(locked) = node.kind() else {
            continue;
        };
        let Some(nar_hash) = locked.locked().get_str("narHash") else {
            // A path input has no NAR hash; it lives outside the store.
            continue;
        };
        let hash: NixHash = nar_hash.parse()?;
        let path = store.build_ca_path(
            "source",
            &CAHash::Nar(hash),
            std::iter::empty::<&StorePath>(),
            false,
        )?;
        paths.push(PathBuf::from(path.to_absolute_path()));
    }
    Ok(paths)
}

/// Which encoding the calling tool reads out of `DIRENV_WATCHES`.
///
/// direnv carries base64(zlib(JSON)); zirenv before its blob change carried a
/// plain path list, one per line, and normalised it after the rc exited. zirenv
/// now emits the blob too, so the inherited value is the only thing that says
/// which encoding this shell will read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WatchFormat {
    Direnv,
    Zirenv,
}

/// The inherited value decides: a blob that inflates is direnv's (and the
/// zirenv that adopted the same encoding); a path list is zirenv's older text
/// list; an absent value means nothing has encoded one yet, so emit the blob
/// both current tools read.
fn sniff_watch_format(raw: &str) -> WatchFormat {
    if decode_direnv_watches(raw).is_some() {
        return WatchFormat::Direnv;
    }
    if raw
        .lines()
        .any(|line| line.contains('/') || line.contains('.'))
    {
        WatchFormat::Zirenv
    } else {
        WatchFormat::Direnv
    }
}

/// direnv's list: base64(zlib(JSON array of {path, modtime, exists})).
fn decode_direnv_watches(raw: &str) -> Option<Vec<serde_json::Value>> {
    let compressed = URL_SAFE.decode(raw).ok()?;
    let mut json = Vec::new();
    ZlibDecoder::new(&compressed[..])
        .read_to_end(&mut json)
        .ok()?;
    serde_json::from_slice(&json).ok()
}

/// zirenv's list: one path per line, with an optional `+` or `-` marker for
/// whether the file existed when the list was rendered.
fn parse_zirenv_watches(raw: &str) -> Vec<String> {
    raw.lines()
        .map(|line| line.strip_prefix(['+', '-']).unwrap_or(line))
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .collect()
}

fn render_zirenv_watches(paths: &[PathBuf]) -> String {
    let mut out = String::new();
    for path in paths {
        out.push_str(&path.to_string_lossy());
        out.push('\n');
    }
    out
}

fn push_unique(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.contains(&path) {
        paths.push(path);
    }
}

/// The watch list in the encoding the calling shell reads. A direnv blob that
/// will not inflate is dropped rather than forced through `direnv watch`: the
/// environment still applies, and the next load rebuilds the list.
fn watch_entries(files: &[PathBuf], rc: &Path) -> Option<String> {
    let inherited = env::var("DIRENV_WATCHES")
        .ok()
        .filter(|raw| !raw.is_empty());
    let format = match &inherited {
        Some(raw) => sniff_watch_format(raw),
        None => WatchFormat::Direnv,
    };

    let mut targets: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
    targets.push(rc);
    match format {
        WatchFormat::Direnv => {
            let decoded = inherited.as_deref().and_then(decode_direnv_watches);
            let mut entries = decoded.unwrap_or_default();

            for file in targets {
                let path = absolute_lexical(file);
                let (modtime, exists) = match fs::metadata(&path) {
                    Ok(meta) => match meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH) {
                        Ok(since) => (since.as_secs(), true),
                        Err(_) => (0, true),
                    },
                    Err(_) => (0, false),
                };
                let entry = serde_json::json!({
                    "path": path.to_string_lossy(),
                    "modtime": modtime,
                    "exists": exists,
                });
                match entries
                    .iter_mut()
                    .find(|existing| existing["path"] == entry["path"])
                {
                    Some(existing) => *existing = entry,
                    None => entries.push(entry),
                }
            }

            let json = serde_json::to_vec(&entries).ok()?;
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(&json).ok()?;
            let compressed = encoder.finish().ok()?;
            Some(URL_SAFE.encode(compressed))
        }
        WatchFormat::Zirenv => {
            let mut paths = Vec::new();
            // sniff_watch_format only returns Zirenv for a value that is not a
            // blob, so the list is safe to read as paths.
            for path in inherited
                .as_deref()
                .map(parse_zirenv_watches)
                .unwrap_or_default()
            {
                push_unique(&mut paths, absolute_lexical(Path::new(&path)));
            }
            for file in targets {
                push_unique(&mut paths, absolute_lexical(file));
            }
            Some(render_zirenv_watches(&paths))
        }
    }
}

/// Resolve a possibly relative path without touching the filesystem, so it
/// works for files that do not exist yet.
fn absolute_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match env::current_dir() {
            Ok(dir) => dir.join(path),
            Err(_) => return path.to_path_buf(),
        }
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

fn import_script(rc: &Path, dir: &Path) -> Result<String, Box<dyn Error>> {
    let text = fs::read_to_string(rc)?;
    let bin = shell_quote(&dir.join("bin").to_string_lossy());

    let mut out = String::with_capacity(text.len() + 1024);
    // PATH_add, but only once: direnv applies the difference between runs, so
    // a plain prepend would add the same entry on every reload.
    out.push_str(&format!(
        "case \":$PATH:\" in *:{bin}:*) ;; *) export PATH={bin}:\"$PATH\" ;; esac\n"
    ));
    out.push_str("__fe_xdg_old=${XDG_DATA_DIRS-}\n");
    out.push_str(&text);
    if !text.ends_with('\n') {
        out.push('\n');
    }
    for key in RESTORED {
        match env::var(key) {
            Ok(value) if !value.is_empty() => {
                out.push_str(&format!("export {key}={}\n", shell_quote(&value)));
            }
            _ => out.push_str(&format!("unset {key}\n")),
        }
    }
    out.push_str(XDG_MERGE);
    Ok(out)
}

fn install_reload(dir: &Path) -> Result<(), Box<dyn Error>> {
    let path = dir.join("bin/nix-direnv-reload");
    let pwd = env::current_dir()?;
    let pwd = pwd.display();
    let script = format!(
        r#"#!/usr/bin/env bash
set -e
if [[ ! -d "{pwd}" ]]; then
  echo "Cannot find source directory; Did you move it?"
  echo "(Looking for "{pwd}")"
  echo 'Cannot force reload with this script - use "direnv reload" manually and then try again'
  exit 1
fi

# rebuild the cache forcefully
_nix_direnv_force_reload=1 direnv exec "{pwd}" true
"#
    );

    if fs::read_to_string(&path).is_ok_and(|existing| existing == script) {
        return Ok(());
    }
    fs::write(&path, &script)?;
    let mut permissions = fs::metadata(&path)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&path, permissions)?;
    Ok(())
}

fn nix() -> Command {
    let mut cmd = Command::new(env::var("NIX_BIN").unwrap_or_else(|_| "nix".into()));
    cmd.args([
        "--no-warn-dirty",
        "--extra-experimental-features",
        "nix-command flakes",
    ]);
    cmd
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn sha1_hex(bytes: &[u8]) -> String {
    hex(&Sha1::digest(bytes))
}

fn shell_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for c in value.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

// --- environment cache ------------------------------------------------------
//
// `.direnv` is per project, so a fresh checkout or a deleted layout directory
// pays `nix print-dev-env` again even though the answer is already known. The
// same files that decide staleness also decide the answer, so their contents
// are the key and the result can live outside the project.

const CACHE_FORMAT: &str = "flake-env-env-v5";

/// The fixed files plus the files the last evaluation imported, without
/// duplicates, in a stable order for the cache key and the watch blob.
fn merge_watch(fixed: &[PathBuf], imported: &[PathBuf]) -> Vec<PathBuf> {
    let mut all = fixed.to_vec();
    all.extend(imported.iter().cloned());
    all.sort();
    all.dedup();
    all
}

fn read_watch_list(path: &Path) -> Vec<PathBuf> {
    fs::read_to_string(path)
        .map(|text| {
            text.lines()
                .filter(|line| !line.is_empty())
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default()
}

fn write_watch_list(path: &Path, watched: &[PathBuf]) -> std::io::Result<()> {
    let mut text = String::new();
    for file in watched {
        text.push_str(&file.to_string_lossy());
        text.push('\n');
    }
    fs::write(path, text)
}

/// Strings that mean a comment or layout edit can still change the answer, or
/// that reach data the parser cannot see. A watched `.nix` file that mentions
/// one falls back to hashing its bytes.
const SEMANTIC_HAZARDS: &[&str] = &[
    "self",
    "lastModified",
    "dirtyRev",
    "__curPos",
    "unsafeGetAttrPos",
    "readFile",
    "readDir",
    "pathExists",
    "filterSource",
    "fetchTree",
    "fetchGit",
    "fetchTarball",
    "fetchurl",
    "./.",
];

/// Hash the parsed form of a Nix file: token kinds and text, without comments
/// or whitespace. Two files that differ only in comments or layout produce the
/// same hash, so the shared cache can answer an edit that Nix would re-evaluate
/// because the flake source hash changed.
fn semantic_hash(bytes: &[u8]) -> Option<[u8; 32]> {
    let text = std::str::from_utf8(bytes).ok()?;
    if SEMANTIC_HAZARDS.iter().any(|hazard| text.contains(hazard)) {
        return None;
    }
    let root = rnix::Root::parse(text);
    if !root.errors().is_empty() {
        return None;
    }
    let mut hasher = Sha256::new();
    hasher.update(b"rnix-tokens-v1");
    for element in root.syntax().descendants_with_tokens() {
        let Some(token) = element.into_token() else {
            continue;
        };
        let kind = token.kind();
        if kind.is_trivia() {
            continue;
        }
        hasher.update((kind as u16).to_le_bytes());
        let text = token.text();
        hasher.update((text.len() as u64).to_le_bytes());
        hasher.update(text.as_bytes());
    }
    Some(hasher.finalize().into())
}

/// Stands in for the project directory inside a cached rc, so one entry
/// serves every checkout with the same flake contents.
const LAYOUT_PLACEHOLDER: &str = "@flake-env-project@";

fn placeholder_project(text: &str, cwd: &Path) -> String {
    let from = format!("{}/", cwd.display());
    let to = format!("{LAYOUT_PLACEHOLDER}/");
    text.replace(&from, &to)
}

fn restore_project(text: &str, cwd: &Path) -> String {
    let from = format!("{LAYOUT_PLACEHOLDER}/");
    let to = format!("{}/", cwd.display());
    text.replace(&from, &to)
}

/// The Nix system string for the current host, or None when unknown.
fn nix_system() -> Option<&'static str> {
    match (env::consts::OS, env::consts::ARCH) {
        ("linux", "aarch64") => Some("aarch64-linux"),
        ("linux", "x86_64") => Some("x86_64-linux"),
        ("macos", "aarch64") => Some("aarch64-darwin"),
        ("macos", "x86_64") => Some("x86_64-darwin"),
        _ => None,
    }
}

fn cache_root() -> Option<PathBuf> {
    match env::var("XDG_CACHE_HOME") {
        Ok(dir) if !dir.is_empty() => return Some(PathBuf::from(dir).join("flake-env")),
        _ => {}
    }
    let home = env::var("HOME").ok()?;
    Some(PathBuf::from(home).join(".cache/flake-env"))
}

fn cache_key(expr: &str, watched: &[PathBuf], flake_dir: &Path) -> Option<String> {
    let system = nix_system()?;
    let mut hasher = Sha256::new();
    hasher.update(CACHE_FORMAT.as_bytes());
    hasher.update([0u8]);
    hasher.update(expr.as_bytes());
    hasher.update([0u8]);
    hasher.update(system.as_bytes());
    for file in watched {
        hasher.update([0u8]);
        // Inside the flake, the path relative to its root identifies the file
        // and survives a different checkout. Outside it, the name is the role.
        let name = file
            .strip_prefix(flake_dir)
            .ok()
            .filter(|relative| !relative.as_os_str().is_empty())
            .map(|relative| relative.to_string_lossy().into_owned())
            .or_else(|| {
                file.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .unwrap_or_default();
        hasher.update(name.as_bytes());
        match fs::read(file) {
            Ok(bytes) => {
                let semantic = file
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext == "nix")
                    .then(|| semantic_hash(&bytes))
                    .flatten();
                match semantic {
                    Some(digest) => {
                        hasher.update([3u8]);
                        hasher.update(digest);
                    }
                    None => {
                        hasher.update([1u8]);
                        hasher.update(&bytes);
                    }
                }
            }
            Err(_) => hasher.update([2u8]),
        }
    }
    // The .envrc decides which expression is used, so it is part of the key.
    if let Ok(bytes) = fs::read(".envrc") {
        hasher.update([0u8, b'e']);
        hasher.update(&bytes);
    }
    Some(hex(&hasher.finalize()))
}

struct CachedEnv {
    rc: String,
    env_path: PathBuf,
    inputs: Vec<PathBuf>,
    watch: Vec<PathBuf>,
    validation: String,
}

fn cache_load(key: &str) -> Option<CachedEnv> {
    let dir = cache_root()?.join(key);
    let rc = fs::read_to_string(dir.join("rc")).ok()?;
    let env_path = PathBuf::from(fs::read_to_string(dir.join("env")).ok()?);
    if fs::metadata(&env_path).is_err() {
        return None;
    }
    let inputs: Vec<PathBuf> = fs::read_to_string(dir.join("inputs"))
        .ok()?
        .lines()
        .map(PathBuf::from)
        .collect();
    if inputs.iter().any(|path| fs::metadata(path).is_err()) {
        return None;
    }
    let watch = read_watch_list(&dir.join("watch"));
    let validation = fs::read_to_string(dir.join("validation")).ok()?;
    Some(CachedEnv {
        rc,
        env_path,
        inputs,
        watch,
        validation,
    })
}

fn cache_store(
    key: &str,
    rc: &str,
    env_path: &Path,
    inputs: &[PathBuf],
    watch: &[PathBuf],
    validation: &str,
) {
    let Some(root) = cache_root() else {
        return;
    };
    let dir = root.join(key);
    let staging = root.join(format!(".{key}.{}", std::process::id()));
    let _ = fs::remove_dir_all(&staging);
    if let Err(err) = fs::create_dir_all(&staging) {
        debug!("cache staging: {err}");
        return;
    }
    let env_file = env_path.to_string_lossy().into_owned();
    let inputs_file = inputs
        .iter()
        .map(|path| format!("{}\n", path.display()))
        .collect::<String>();
    let watch_file = watch
        .iter()
        .map(|path| format!("{}\n", path.display()))
        .collect::<String>();
    let written = fs::write(staging.join("rc"), rc)
        .and_then(|()| fs::write(staging.join("env"), env_file))
        .and_then(|()| fs::write(staging.join("inputs"), inputs_file))
        .and_then(|()| fs::write(staging.join("watch"), watch_file))
        .and_then(|()| fs::write(staging.join("validation"), validation));
    if let Err(err) = written {
        debug!("cache write: {err}");
        let _ = fs::remove_dir_all(&staging);
        return;
    }
    let _ = fs::remove_dir_all(&dir);
    if let Err(err) = fs::rename(&staging, &dir) {
        debug!("cache rename: {err}");
        let _ = fs::remove_dir_all(&staging);
        return;
    }
    cache_prune(&root);
}

/// Drop entries written more than a month ago. Called on write, so the cache
/// cannot grow without bound.
fn cache_prune(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 24 * 60 * 60);
    for entry in entries.flatten() {
        let path = entry.path();
        let stale = fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .map(|modified| modified < cutoff)
            .unwrap_or(false);
        if stale {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

/// Rebuild `.direnv` from the cache. Returns false when there is nothing
/// usable, in which case the caller evaluates the flake.
fn restore_cached(
    expr: &str,
    fixed: &[PathBuf],
    flake_dir: &Path,
    dir: &Path,
    profile: &Path,
    rc: &Path,
    sidecar: &Path,
) -> bool {
    // Escape hatch for measurements and for bisecting a bad entry.
    if env::var_os("FLAKE_ENV_NO_CACHE").is_some() {
        return false;
    }
    // The entry is found by the fixed files alone, so a deleted layout
    // directory still finds it. The imported files are re-hashed from the
    // entry's watch list to decide whether the answer still holds.
    let Some(key) = cache_key(expr, fixed, flake_dir) else {
        return false;
    };
    let Some(cached) = cache_load(&key) else {
        return false;
    };
    let watched = merge_watch(fixed, &cached.watch);
    let Some(validation) = cache_key(expr, &watched, flake_dir) else {
        return false;
    };
    if validation != cached.validation {
        return false;
    }

    // Opening a daemon connection costs ~14ms; overlap it with the writes.
    let daemon = std::thread::spawn(Daemon::connect);

    let _ = fs::create_dir_all(dir);
    let cwd = env::current_dir().unwrap_or_else(|_| dir.to_path_buf());
    let text = restore_project(&cached.rc, &cwd);
    if fs::write(rc, text).is_err() {
        return false;
    }
    let _ = write_watch_list(sidecar, &cached.watch);
    let _ = fs::remove_file(profile);
    if symlink(&cached.env_path, profile).is_err() {
        return false;
    }

    let inputs = dir.join("flake-inputs");
    let _ = fs::create_dir_all(&inputs);
    let mut pairs = vec![(profile.to_path_buf(), cached.env_path.clone())];
    pairs.extend(link_pairs(&inputs, &cached.inputs));
    root(daemon, &pairs);
    true
}

/// Record the environment just built, so the next project with the same flake
/// contents does not evaluate it again.
fn store_cached(expr: &str, fixed: &[PathBuf], flake_dir: &Path, renewed: &Renewed) {
    let Some(key) = cache_key(expr, fixed, flake_dir) else {
        return;
    };
    let watched = merge_watch(fixed, &renewed.watch);
    let Some(validation) = cache_key(expr, &watched, flake_dir) else {
        return;
    };
    // Anything that names this project becomes a placeholder, so one entry
    // serves every checkout with the same flake contents. The layout
    // directory and variables such as `out` and `NIX_LDFLAGS` all hang off
    // the project directory.
    let cwd = env::current_dir().unwrap_or_default();
    let text = placeholder_project(&renewed.text, &cwd);
    cache_store(
        &key,
        &text,
        &renewed.env_path,
        &renewed.inputs,
        &renewed.watch,
        &validation,
    );
}

// --- nix daemon client ------------------------------------------------------
//
// Just enough of the worker protocol to register a garbage-collection root.
// `nix build --out-link` does the same work but costs a process launch (~30ms)
// per root, which is most of the rebuild path. Any failure here falls back to
// that command, so the client only has to be fast, not complete.

use std::io::Read as _;
use std::io::Write as _;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixStream;

const WORKER_MAGIC_1: u64 = 0x6e69_7863;
const WORKER_MAGIC_2: u64 = 0x6478_696f;
/// Protocol 1.19 keeps the stderr stream free of the activity tags that 1.20
/// added, and keeps errors as a plain string plus a status code.
const CLIENT_VERSION: u64 = (1 << 8) | 19;
const OP_ADD_INDIRECT_ROOT: u64 = 12;
const STDERR_NEXT: u64 = 0x6f6c_6d67;
const STDERR_LAST: u64 = 0x616c_7473;
const STDERR_ERROR: u64 = 0x6378_7470;

struct Daemon {
    stream: UnixStream,
}

impl Daemon {
    fn connect() -> Option<Self> {
        let socket = socket_path()?;
        let stream = match UnixStream::connect(&socket) {
            Ok(stream) => stream,
            Err(err) => {
                debug!("daemon connect {}: {err}", socket.display());
                return None;
            }
        };
        let mut daemon = Self { stream };
        match daemon.handshake() {
            Ok(()) => Some(daemon),
            Err(err) => {
                debug!("daemon handshake: {err}");
                None
            }
        }
    }

    /// Magic, protocol version, the two obsolete fields the daemon still reads,
    /// and the stderr terminator that closes its startup logging phase.
    fn handshake(&mut self) -> Result<(), Box<dyn Error>> {
        let mut greeting = Vec::with_capacity(16);
        greeting.extend_from_slice(&WORKER_MAGIC_1.to_le_bytes());
        greeting.extend_from_slice(&CLIENT_VERSION.to_le_bytes());
        self.stream.write_all(&greeting)?;
        self.stream.flush()?;

        let magic = self.get_u64()?;
        if magic != WORKER_MAGIC_2 {
            return Err(format!("daemon magic {magic:#x}").into());
        }
        let version = self.get_u64()?;
        if version >> 8 != 1 || version & 0xff < 10 {
            return Err(format!("daemon protocol version {version:#x}").into());
        }

        // Obsolete CPU affinity and reserve space. The daemon reads both for
        // protocol 1.11 and 1.14.
        self.stream.write_all(&[0u8; 16])?;
        self.stream.flush()?;
        self.read_stderr()
    }

    /// Register `link` as an indirect root. The link must already point at the
    /// store path it is meant to keep alive.
    fn add_indirect_root(&mut self, link: &Path) -> Result<(), Box<dyn Error>> {
        let path = link.to_string_lossy();
        let mut frame = Vec::with_capacity(16 + path.len());
        frame.extend_from_slice(&OP_ADD_INDIRECT_ROOT.to_le_bytes());
        frame.extend_from_slice(&(path.len() as u64).to_le_bytes());
        frame.extend_from_slice(path.as_bytes());
        frame.resize(16 + path.len().div_ceil(8) * 8, 0);

        self.stream.write_all(&frame)?;
        self.stream.flush()?;
        self.read_stderr()?;
        let _result = self.get_u64()?;
        Ok(())
    }

    fn read_stderr(&mut self) -> Result<(), Box<dyn Error>> {
        loop {
            match self.get_u64()? {
                STDERR_LAST => return Ok(()),
                STDERR_NEXT => {
                    let _message = self.get_str()?;
                }
                STDERR_ERROR => {
                    let message = self.get_str()?;
                    let _status = self.get_u64()?;
                    return Err(message.into());
                }
                tag => return Err(format!("unexpected stderr tag {tag:#x}").into()),
            }
        }
    }

    fn get_u64(&mut self) -> Result<u64, Box<dyn Error>> {
        let mut bytes = [0u8; 8];
        self.stream.read_exact(&mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn get_str(&mut self) -> Result<String, Box<dyn Error>> {
        let len = self.get_u64()? as usize;
        let mut bytes = vec![0u8; len];
        self.stream.read_exact(&mut bytes)?;
        let padding = (8 - len % 8) % 8;
        if padding > 0 {
            let mut skip = [0u8; 8];
            self.stream.read_exact(&mut skip[..padding])?;
        }
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}

fn socket_path() -> Option<PathBuf> {
    if let Ok(remote) = env::var("NIX_REMOTE") {
        if let Some(path) = remote.strip_prefix("unix://") {
            return Some(PathBuf::from(path));
        }
        if !matches!(remote.as_str(), "" | "auto" | "daemon") {
            // ssh:// and friends are not the local daemon.
            return None;
        }
    }
    let state = env::var("NIX_STATE_DIR").unwrap_or_else(|_| "/nix/var/nix".into());
    Some(PathBuf::from(state).join("daemon-socket/socket"))
}

/// Register every pair as a gcroot, falling back to `nix build --out-link`
/// when the daemon is unreachable or refuses.
fn root(daemon: std::thread::JoinHandle<Option<Daemon>>, pairs: &[(PathBuf, PathBuf)]) {
    if register_gcroots(daemon, pairs) {
        return;
    }
    debug!(
        "daemon rooting failed; falling back to nix for {} roots",
        pairs.len()
    );
    for (link, target) in pairs {
        match nix()
            .args(["build", "--out-link"])
            .arg(link)
            .arg(target)
            .status()
        {
            Ok(status) if status.success() => {}
            Ok(status) => debug!("nix build --out-link {} exited {status}", link.display()),
            Err(err) => debug!("nix build --out-link {} failed: {err}", link.display()),
        }
    }
}

/// Nix base32, used for store paths and gcroot names.
fn nix_base32(data: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";
    let length = (data.len() * 8 - 1) / 5 + 1;
    let mut out = vec![0u8; length];
    for n in 0..length {
        let bit = n * 5;
        let byte = bit / 8;
        let shift = bit % 8;
        let mut value = u16::from(data[byte]) >> shift;
        if byte + 1 < data.len() {
            value |= u16::from(data[byte + 1]) << (8 - shift);
        }
        out[length - n - 1] = ALPHABET[(value & 0x1f) as usize];
    }
    String::from_utf8(out).unwrap_or_default()
}

/// The path Nix uses for a gcroot link: absolute, with symlinked ancestors
/// resolved and the last component kept.
fn canonical_link(link: &Path) -> Option<PathBuf> {
    let absolute = absolute_lexical(link);
    match (absolute.parent(), absolute.file_name()) {
        (Some(parent), Some(name)) => Some(fs::canonicalize(parent).ok()?.join(name)),
        _ => Some(absolute),
    }
}

/// Nix names an indirect root after the SHA-1 of the link path, in Nix base32.
/// Reproducing the name lets us see that a root is already in place and skip
/// the daemon connection.
fn auto_root_path(link: &Path) -> Option<PathBuf> {
    let digest = Sha1::digest(link.to_string_lossy().as_bytes());
    let state = env::var("NIX_STATE_DIR").unwrap_or_else(|_| "/nix/var/nix".into());
    Some(
        PathBuf::from(state)
            .join("gcroots/auto")
            .join(nix_base32(&digest)),
    )
}

fn already_rooted(link: &Path) -> bool {
    let Some(auto) = auto_root_path(link) else {
        return false;
    };
    fs::read_link(&auto)
        .map(|target| target == link)
        .unwrap_or(false)
}

/// Symlink each link/target pair and register it as a gcroot over one daemon
/// connection. Returns false when the daemon is not reachable or refuses.
fn register_gcroots(
    daemon: std::thread::JoinHandle<Option<Daemon>>,
    pairs: &[(PathBuf, PathBuf)],
) -> bool {
    if pairs.is_empty() {
        return true;
    }
    let Ok(cwd) = env::current_dir() else {
        return false;
    };
    let mut pending = Vec::new();
    for (link, target) in pairs {
        let link = if link.is_absolute() {
            link.clone()
        } else {
            cwd.join(link)
        };
        let Some(link) = canonical_link(&link) else {
            return false;
        };
        // A directory here is not ours to remove.
        let _ = fs::remove_file(&link);
        if symlink(target, &link).is_err() {
            return false;
        }
        if !already_rooted(&link) {
            pending.push(link);
        }
    }
    if pending.is_empty() {
        // Nothing to register, so do not wait for a connection nobody needs.
        return true;
    }

    let Some(mut daemon) = daemon.join().unwrap_or(None) else {
        return false;
    };
    for absolute in pending {
        if let Err(err) = daemon.add_indirect_root(&absolute) {
            debug!("gcroot {} failed: {err}", absolute.display());
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nix_base32_matches_gcroot_names() {
        // Verified against an existing /nix/var/nix/gcroots/auto entry.
        let path =
            "/tmp/cold-exp/modified/.direnv/flake-inputs/59pnz1gpkii5dk7yqicznp9b4rxcnp63-source";
        let digest = Sha1::digest(path.as_bytes());
        assert_eq!(nix_base32(&digest), "c9gqwgmi7x17lxcazqlw2sk5z4j12g30");
    }

    #[test]
    fn placeholder_round_trips() {
        let cwd = Path::new("/tmp/project");
        let text = "export out='/tmp/project/outputs/out'\n";
        let stored = placeholder_project(text, cwd);
        assert!(!stored.contains("/tmp/project"));
        assert_eq!(restore_project(&stored, cwd), text);
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn help_and_version_do_not_select_a_flake() {
        assert_eq!(invocation(&args(&["--help"])), Ok(Invocation::Help));
        assert_eq!(invocation(&args(&["-h"])), Ok(Invocation::Help));
        assert_eq!(invocation(&args(&["--version"])), Ok(Invocation::Version));
        assert_eq!(invocation(&args(&["-V"])), Ok(Invocation::Version));
        assert!(invocation(&args(&["--nope"])).is_err());
        assert_eq!(
            invocation(&args(&[".#devShell"])),
            Ok(Invocation::Build {
                expr: ".#devShell".into()
            })
        );
        assert_eq!(
            invocation(&args(&[])),
            Ok(Invocation::Build { expr: ".".into() })
        );
    }

    #[test]
    fn semantic_hash_ignores_comments_and_layout() {
        let plain = b"{ x = 1; }";
        let noisy = b"# comment\n{   x\n  = 1; }\n\n";
        assert_eq!(semantic_hash(plain), semantic_hash(noisy));
        assert_ne!(semantic_hash(plain), semantic_hash(b"{ x = 2; }"));
        // A string's contents are semantic, whitespace included.
        assert_ne!(
            semantic_hash(b"{ x = \"a b\"; }"),
            semantic_hash(b"{ x = \"ab\"; }")
        );
    }

    #[test]
    fn semantic_hash_falls_back_on_hazards_and_errors() {
        assert!(semantic_hash(b"{ self = 1; }").is_none());
        assert!(semantic_hash(b"{ src = ./. + \"/x\"; }").is_none());
        assert!(semantic_hash(b"{ x = readFile ./f; }").is_none());
        assert!(semantic_hash(b"{ x = ").is_none());
    }

    #[test]
    fn zirenv_watch_lists_parse_and_render() {
        let parsed = parse_zirenv_watches("+/a/.envrc\n-/b/flake.nix\n\n/a/bare\n");
        assert_eq!(parsed, ["/a/.envrc", "/b/flake.nix", "/a/bare"]);

        let paths = [PathBuf::from("/a"), PathBuf::from("/b")];
        assert_eq!(render_zirenv_watches(&paths), "/a\n/b\n");
    }

    #[test]
    fn watch_format_follows_the_value() {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(br#"[{"path":"/a","modtime":1,"exists":true}]"#)
            .unwrap();
        let blob = URL_SAFE.encode(encoder.finish().unwrap());
        assert_eq!(sniff_watch_format(&blob), WatchFormat::Direnv);
        assert!(decode_direnv_watches(&blob).is_some());

        let list = "+/a/.envrc\n+/a/flake.nix\n";
        assert_eq!(sniff_watch_format(list), WatchFormat::Zirenv);
        assert!(decode_direnv_watches(list).is_none());

        // One relative path is legal base64, but it does not inflate.
        assert_eq!(sniff_watch_format("flake.nix"), WatchFormat::Zirenv);
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("flake-env-{tag}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn merge_watch_sorts_and_dedupes() {
        let fixed = [PathBuf::from("/b"), PathBuf::from("/a")];
        let imported = [PathBuf::from("/b"), PathBuf::from("/c")];
        assert_eq!(
            merge_watch(&fixed, &imported),
            ["/a", "/b", "/c"].map(PathBuf::from)
        );
    }

    #[test]
    fn trace_watch_files_keeps_the_flake_tree() {
        let dir = temp_dir("trace");
        fs::write(dir.join("flake.nix"), "{ }").unwrap();
        fs::write(dir.join("devshell.nix"), "{ }").unwrap();
        let trace = [
            dir.join("flake.nix"),
            dir.join("devshell.nix"),
            PathBuf::from("/nix/store/not-the-flake/flake.nix"),
            PathBuf::from("«nix-internal»/derivation-internal.nix"),
        ];
        let watch = trace_watch_files(&trace, &dir);
        assert_eq!(watch.len(), 2);
        assert!(watch.iter().any(|path| path.ends_with("devshell.nix")));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cache_key_ignores_comments_only_for_safe_flakes() {
        let dir = temp_dir("key");
        let flake = dir.join("flake.nix");
        let watched = [flake.clone()];
        fs::write(&flake, "{ x = 1; }").unwrap();
        let plain = cache_key(".", &watched, &dir).unwrap();
        fs::write(&flake, "# comment\n{ x = 1; }\n").unwrap();
        assert_eq!(cache_key(".", &watched, &dir).unwrap(), plain);
        fs::write(&flake, "{ x = 2; }").unwrap();
        assert_ne!(cache_key(".", &watched, &dir).unwrap(), plain);
        // `self` makes comment and layout edits unsafe to ignore.
        fs::write(&flake, "{ self = 1; }").unwrap();
        let hazard = cache_key(".", &watched, &dir).unwrap();
        fs::write(&flake, "# comment\n{ self = 1; }\n").unwrap();
        assert_ne!(cache_key(".", &watched, &dir).unwrap(), hazard);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn scan_nix_files_is_bounded() {
        let dir = temp_dir("scan");
        for index in 0..3 {
            fs::write(dir.join(format!("f{index}.nix")), "{ }").unwrap();
        }
        fs::write(dir.join("flake.lock"), "{}").unwrap();
        assert_eq!(scan_nix_files(&dir, 10).len(), 3);
        assert!(scan_nix_files(&dir, 2).is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }
}
