//! flake-env: a cached devShell for direnv, flake-only.
//!
//! This is a transcription of nix-direnv's `use_flake` with the shell work
//! moved in-process. The binary prints shell code and the simpled direnvrc
//! evaluates it, which is how direnv applies an environment.
//!
//! What stayed an external process: the three nix commands that need the
//! daemon, and one `direnv watch` call. Everything else that nix-direnv
//! spawned is done here: version checks, the profile hash, the mtime scan,
//! the reload helper, the temp directory and its cleanup.

use std::env;
use std::error::Error;
use std::fmt::Write;
use std::fs;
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
    let expr = args.first().map(String::as_str).unwrap_or(".");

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

    let mut watched = vec![
        PathBuf::from(env::var("HOME").unwrap_or_default()).join(".direnvrc"),
        PathBuf::from(env::var("HOME").unwrap_or_default()).join(".config/direnv/direnvrc"),
    ];
    if flake_dir.is_dir() {
        for name in ["flake.nix", "flake.lock", "devshell.toml"] {
            watched.push(flake_dir.join(name));
        }
    }

    let fresh = !force_reload() && is_fresh(&rc, &profile, &watched);
    let rc = if fresh {
        rc
    } else if restore_cached(expr, &watched, &dir, &profile, &rc) {
        // Same flake contents seen before, in this project or elsewhere. The
        // environment is already in the store, so nix has nothing to add.
        t.mark("cache hit");
        rc
    } else {
        let out = renew(&dir, &profile, &rc, &args, &flake_dir, flake_uri, &mut t);
        t.mark("renew");
        if out.is_ok() {
            store_cached(expr, &watched, &rc, &profile, &flake_dir);
        }
        out?
    };

    // Register the watches direnv uses to decide that this environment is
    // stale. After the rebuild, not before: the rc file is one of the watches
    // and rewriting it would immediately mark the environment stale again.
    // Compressing the blob here avoids a `direnv watch` process on every load;
    // the fork remains as a fallback.
    let mut out = match watch_entries(&watched, &rc) {
        Some(blob) => format!("export DIRENV_WATCHES={}\n", shell_quote(&blob)),
        None => direnv_watch(&watched, &rc)?,
    };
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
    watched.iter().all(|file| {
        fs::metadata(file)
            .and_then(|meta| meta.modified())
            .map(|time| time <= rc_time)
            .unwrap_or(true)
    })
}

fn renew(
    dir: &Path,
    profile: &Path,
    rc: &Path,
    args: &[String],
    flake_dir: &Path,
    flake_uri: &str,
    t: &mut Timings,
) -> Result<PathBuf, Box<dyn Error>> {
    let tmp = dir.join(format!("flake-tmp-profile.{}", std::process::id()));
    let log_path = dir.join("nix-output.log");

    // Opening a daemon connection costs ~14ms of store setup. Start it before
    // the evaluation so it overlaps with it.
    let daemon = std::thread::spawn(Daemon::connect);

    let log = fs::File::create(&log_path)?;
    let output = nix()
        .args(["print-dev-env", "--profile"])
        .arg(&tmp)
        .args(args)
        .stderr(Stdio::from(log))
        .output()?;

    t.mark("print-dev-env");
    if !output.status.success() {
        let _ = fs::remove_file(&tmp);
        // A broken flake should not take the working environment with it.
        if rc.exists() {
            eprintln!(
                "flake-env: devShell evaluation failed, keeping the previous environment (see {})",
                log_path.display()
            );
            return Ok(rc.to_path_buf());
        }
        return Err(format!("nix print-dev-env failed; see {}", log_path.display()).into());
    }

    let text = pin_build_top(
        String::from_utf8(output.stdout)?.trim_end_matches('\n'),
        dir,
    )?;
    clean_gcroots(dir)?;
    fs::write(rc, format!("{text}\n"))?;
    t.mark("write rc");

    let mut pairs = Vec::new();
    // `--profile` leaves a chain of relative links; the root has to point at
    // the store path itself, or it dangles after the temporary links are
    // cleaned up.
    let target = fs::canonicalize(&tmp)
        .map_err(|err| format!("print-dev-env left no profile at {}: {err}", tmp.display()))?;
    pairs.push((profile.to_path_buf(), target));
    pairs.extend(input_pairs(dir, flake_dir, flake_uri)?);
    t.mark("input paths");

    let rooted = register_gcroots(daemon, &pairs);
    if !rooted {
        for (link, target) in &pairs {
            let _ = nix()
                .args(["build", "--out-link"])
                .arg(link)
                .arg(target)
                .stderr(Stdio::null())
                .status();
        }
    }
    t.mark("roots");

    let _ = fs::remove_file(&tmp);
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("flake-tmp-profile")
        {
            let path = entry.path();
            let _ = if path.is_dir() {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            };
        }
    }
    Ok(rc.to_path_buf())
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

fn clean_gcroots(dir: &Path) -> Result<(), Box<dyn Error>> {
    let _ = fs::remove_dir_all(dir.join("flake-inputs"));
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("flake-profile") && !name.starts_with("nix-profile") {
            continue;
        }
        let path = entry.path();
        let _ = if path.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
    }
    Ok(())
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
    if env::var_os("FLAKE_ENV_DEBUG").is_some() {
        match &computed {
            Ok(paths) => {
                for path in paths {
                    eprintln!(
                        "flake-env: input {} exists={}",
                        path.display(),
                        path.exists()
                    );
                }
            }
            Err(err) => eprintln!("flake-env: lock not usable: {err}"),
        }
    }
    let store_paths = match computed {
        Ok(paths) if !paths.is_empty() && paths.iter().all(|path| path.exists()) => paths,
        // Something the lock describes is not in the store yet. Fall back to
        // nix, which can fetch it.
        _ => archive_store_paths(flake_dir, flake_uri)?,
    };

    Ok(store_paths
        .into_iter()
        .map(|path| {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            (inputs.join(name), path)
        })
        .collect())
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
        let output = nix()
            .args([
                "flake",
                "archive",
                "--json",
                "--no-write-lock-file",
                "--",
                "path:.",
            ])
            .current_dir(&copy)
            .stderr(Stdio::null())
            .output();
        let _ = fs::remove_dir_all(&copy);
        if let Ok(output) = output
            && output.status.success()
        {
            return Ok(String::from_utf8(output.stdout)?);
        }
    }

    let output = nix()
        .args([
            "flake",
            "archive",
            "--json",
            "--no-write-lock-file",
            "--",
            flake_uri,
        ])
        .stderr(Stdio::null())
        .output()?;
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

/// direnv stores its watch list as base64(zlib(JSON)) in `DIRENV_WATCHES`.
/// Reproducing it costs microseconds; asking direnv costs a process.
fn watch_entries(files: &[PathBuf], rc: &Path) -> Option<String> {
    let debug = env::var_os("FLAKE_ENV_DEBUG").is_some();
    let mut entries: Vec<serde_json::Value> = match env::var("DIRENV_WATCHES") {
        Ok(raw) if !raw.is_empty() => {
            let compressed = match URL_SAFE.decode(&raw) {
                Ok(bytes) => bytes,
                Err(err) => {
                    if debug {
                        eprintln!("flake-env: watch decode base64: {err}");
                    }
                    return None;
                }
            };
            let mut json = Vec::new();
            if let Err(err) = ZlibDecoder::new(&compressed[..]).read_to_end(&mut json) {
                if debug {
                    eprintln!("flake-env: watch decode zlib: {err}");
                }
                return None;
            }
            match serde_json::from_slice(&json) {
                Ok(entries) => entries,
                Err(err) => {
                    if debug {
                        eprintln!("flake-env: watch decode json: {err}");
                    }
                    return None;
                }
            }
        }
        _ => Vec::new(),
    };

    for file in files.iter().chain(std::iter::once(&rc.to_path_buf())) {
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

fn direnv_watch(files: &[PathBuf], rc: &Path) -> Result<String, Box<dyn Error>> {
    let direnv = env::var("direnv").unwrap_or_else(|_| "direnv".into());
    let output = Command::new(direnv)
        .arg("watch")
        .arg("bash")
        .args(files)
        .arg(rc)
        .stderr(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err("direnv watch failed".into());
    }
    Ok(String::from_utf8(output.stdout)?)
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
        "#!/usr/bin/env bash\n\
         set -e\n\
         if [[ ! -d \"{pwd}\" ]]; then\n\
         \x20 echo \"Cannot find source directory; Did you move it?\"\n\
         \x20 echo \"(Looking for \"{pwd}\")\"\n\
         \x20 echo 'Cannot force reload with this script - use \"direnv reload\" manually and then try again'\n\
         \x20 exit 1\n\
         fi\n\
         \n\
         # rebuild the cache forcefully\n\
         _nix_direnv_force_reload=1 direnv exec \"{pwd}\" true\n"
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

fn sha1_hex(bytes: &[u8]) -> String {
    let digest = Sha1::digest(bytes);
    let mut out = String::with_capacity(40);
    let _ = write!(out, "{digest:x}");
    out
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

const CACHE_FORMAT: &str = "flake-env-env-v1";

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

fn cache_key(expr: &str, watched: &[PathBuf]) -> Option<String> {
    let system = nix_system()?;
    let mut hasher = Sha256::new();
    hasher.update(CACHE_FORMAT.as_bytes());
    hasher.update([0u8]);
    hasher.update(expr.as_bytes());
    hasher.update([0u8]);
    hasher.update(system.as_bytes());
    for file in watched {
        hasher.update([0u8]);
        // The file name identifies the role; the directory must not matter,
        // or every checkout of the same project would get its own entry.
        let name = file
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        hasher.update(name.as_bytes());
        match fs::read(file) {
            Ok(bytes) => {
                hasher.update([1u8]);
                hasher.update(&bytes);
            }
            Err(_) => hasher.update([2u8]),
        }
    }
    // The .envrc decides which expression is used, so it is part of the key.
    if let Ok(bytes) = fs::read(".envrc") {
        hasher.update([0u8, b'e']);
        hasher.update(&bytes);
    }
    let digest = hasher.finalize();
    let mut key = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(key, "{byte:02x}");
    }
    Some(key)
}

struct CachedEnv {
    rc: String,
    env_path: PathBuf,
    inputs: Vec<PathBuf>,
}

fn cache_load(key: &str) -> Option<CachedEnv> {
    let dir = cache_root()?.join(key);
    let rc = fs::read_to_string(dir.join("rc")).ok()?;
    let meta: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("meta.json")).ok()?).ok()?;
    let env_path = PathBuf::from(meta.get("env")?.as_str()?);
    if fs::metadata(&env_path).is_err() {
        return None;
    }
    let mut inputs = Vec::new();
    for input in meta.get("inputs")?.as_array()? {
        let path = PathBuf::from(input.as_str()?);
        if fs::metadata(&path).is_err() {
            return None;
        }
        inputs.push(path);
    }
    Some(CachedEnv {
        rc,
        env_path,
        inputs,
    })
}

fn cache_store(key: &str, rc: &str, env_path: &Path, inputs: &[PathBuf]) {
    let Some(root) = cache_root() else {
        return;
    };
    let dir = root.join(key);
    let staging = root.join(format!(".{key}.{}", std::process::id()));
    let _ = fs::remove_dir_all(&staging);
    if fs::create_dir_all(&staging).is_err() {
        return;
    }
    let meta = serde_json::json!({
        "env": env_path.to_string_lossy(),
        "inputs": inputs.iter().map(|path| path.to_string_lossy()).collect::<Vec<_>>(),
    });
    if fs::write(staging.join("rc"), rc).is_err()
        || fs::write(staging.join("meta.json"), meta.to_string()).is_err()
    {
        let _ = fs::remove_dir_all(&staging);
        return;
    }
    let _ = fs::remove_dir_all(&dir);
    if fs::rename(&staging, &dir).is_err() {
        let _ = fs::remove_dir_all(&staging);
        return;
    }
    cache_prune(&root);
}

/// Drop entries that nothing has used for a month. Called on write, so the
/// cache cannot grow without bound.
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
fn restore_cached(expr: &str, watched: &[PathBuf], dir: &Path, profile: &Path, rc: &Path) -> bool {
    // Escape hatch for measurements and for bisecting a bad entry.
    if env::var_os("FLAKE_ENV_NO_CACHE").is_some() {
        return false;
    }
    let Some(key) = cache_key(expr, watched) else {
        return false;
    };
    let Some(cached) = cache_load(&key) else {
        return false;
    };

    // Opening a daemon connection costs ~14ms; overlap it with the writes.
    let daemon = std::thread::spawn(Daemon::connect);

    let _ = fs::create_dir_all(dir);
    let cwd = env::current_dir().unwrap_or_else(|_| dir.to_path_buf());
    let text = restore_project(&cached.rc, &cwd);
    if fs::write(rc, text).is_err() {
        return false;
    }
    let _ = fs::remove_file(profile);
    if symlink(&cached.env_path, profile).is_err() {
        return false;
    }

    let mut pairs = vec![(profile.to_path_buf(), cached.env_path.clone())];
    let inputs = dir.join("flake-inputs");
    let _ = fs::create_dir_all(&inputs);
    for path in &cached.inputs {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        pairs.push((inputs.join(name), path.clone()));
    }
    if !register_gcroots(daemon, &pairs) {
        for (link, target) in &pairs {
            let _ = nix()
                .args(["build", "--out-link"])
                .arg(link)
                .arg(target)
                .stderr(Stdio::null())
                .status();
        }
    }
    true
}

/// Record the environment just built, so the next project with the same flake
/// contents does not evaluate it again.
fn store_cached(expr: &str, watched: &[PathBuf], rc: &Path, profile: &Path, flake_dir: &Path) {
    let cwd = env::current_dir().unwrap_or_default();
    let (Some(key), Ok(text), Ok(env_path)) = (
        cache_key(expr, watched),
        fs::read_to_string(rc),
        fs::canonicalize(profile),
    ) else {
        return;
    };
    // Anything that names this project becomes a placeholder, so one entry
    // serves every checkout with the same flake contents. The layout
    // directory and variables such as `out` and `NIX_LDFLAGS` all hang off
    // the project directory.
    let text = placeholder_project(&text, &cwd);
    let inputs = input_store_paths(&flake_dir.join("flake.lock"))
        .unwrap_or_default()
        .into_iter()
        .filter(|path| path.exists())
        .collect::<Vec<_>>();
    cache_store(&key, &text, &env_path, &inputs);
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
        let debug = env::var_os("FLAKE_ENV_DEBUG").is_some();
        let socket = socket_path()?;
        let stream = match UnixStream::connect(&socket) {
            Ok(stream) => stream,
            Err(err) => {
                if debug {
                    eprintln!("flake-env: daemon connect {}: {err}", socket.display());
                }
                return None;
            }
        };
        let mut daemon = Self { stream };

        daemon.put_u64(WORKER_MAGIC_1);
        daemon.put_u64(CLIENT_VERSION);
        if let Err(err) = daemon.stream.flush() {
            if debug {
                eprintln!("flake-env: daemon flush: {err}");
            }
            return None;
        }

        let magic = match daemon.get_u64() {
            Ok(magic) => magic,
            Err(err) => {
                if debug {
                    eprintln!("flake-env: daemon read magic: {err}");
                }
                return None;
            }
        };
        if magic != WORKER_MAGIC_2 {
            if debug {
                eprintln!("flake-env: daemon magic {magic:#x}");
            }
            return None;
        }
        let version = match daemon.get_u64() {
            Ok(version) => version,
            Err(err) => {
                if debug {
                    eprintln!("flake-env: daemon read version: {err}");
                }
                return None;
            }
        };
        if version >> 8 != 1 || version & 0xff < 10 {
            if debug {
                eprintln!("flake-env: daemon version {version:#x}");
            }
            return None;
        }

        // Both are obsolete values the daemon still reads for 1.11 and 1.14.
        daemon.put_u64(0);
        daemon.put_u64(0);
        if let Err(err) = daemon.stream.flush() {
            if debug {
                eprintln!("flake-env: daemon flush: {err}");
            }
            return None;
        }

        // The daemon closes its startup logging phase with a stderr
        // terminator before it reads the first operation.
        if let Err(err) = daemon.read_stderr() {
            if debug {
                eprintln!("flake-env: daemon handshake: {err}");
            }
            return None;
        }
        Some(daemon)
    }

    /// Register `link` as an indirect root. The link must already point at the
    /// store path it is meant to keep alive.
    fn add_indirect_root(&mut self, link: &Path) -> Result<(), Box<dyn Error>> {
        self.put_u64(OP_ADD_INDIRECT_ROOT);
        self.put_str(&link.to_string_lossy())?;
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

    fn put_u64(&mut self, value: u64) {
        let _ = self.stream.write_all(&value.to_le_bytes());
    }

    fn put_str(&mut self, value: &str) -> Result<(), Box<dyn Error>> {
        self.put_u64(value.len() as u64);
        self.stream.write_all(value.as_bytes())?;
        let padding = (8 - value.len() % 8) % 8;
        self.stream.write_all(&[0u8; 8][..padding])?;
        Ok(())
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
    match env::var("NIX_REMOTE") {
        Ok(remote) if remote.starts_with("unix://") => {
            return Some(PathBuf::from(remote.trim_start_matches("unix://")));
        }
        Ok(remote) if remote.is_empty() || remote == "auto" || remote == "daemon" => {}
        Ok(_) => return None,
        Err(_) => {}
    }
    let state = env::var("NIX_STATE_DIR").unwrap_or_else(|_| "/nix/var/nix".into());
    Some(PathBuf::from(state).join("daemon-socket/socket"))
}

/// Symlink each link/target pair and register it as a gcroot, over one daemon
/// connection. Returns false when the daemon is not reachable or refuses,
/// which leaves the caller to fall back to `nix build --out-link`.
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

/// Nix registers an indirect root as a symlink in `gcroots/auto` whose name is
/// the SHA-1 of the root link path, in Nix base32. Reproducing the name lets us
/// see that a root is already in place and skip the daemon connection.
fn auto_root_path(link: &Path) -> Option<PathBuf> {
    let absolute = absolute_lexical(link);
    let absolute = match (absolute.parent(), absolute.file_name()) {
        (Some(parent), Some(name)) => fs::canonicalize(parent).ok()?.join(name),
        _ => absolute,
    };
    let digest = Sha1::digest(absolute.to_string_lossy().as_bytes());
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
        .map(|target| target == absolute_lexical(link))
        .unwrap_or(false)
}

fn register_gcroots(
    daemon: std::thread::JoinHandle<Option<Daemon>>,
    pairs: &[(PathBuf, PathBuf)],
) -> bool {
    if pairs.is_empty() {
        return true;
    }
    let mut pending = Vec::new();
    for (link, target) in pairs {
        let absolute = match env::current_dir() {
            Ok(dir) => dir.join(link),
            Err(_) => return false,
        };
        let _ = fs::remove_file(&absolute);
        if symlink(target, &absolute).is_err() {
            return false;
        }
        if !already_rooted(&absolute) {
            pending.push(absolute);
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
            if env::var_os("FLAKE_ENV_DEBUG").is_some() {
                eprintln!("flake-env: gcroot {} failed: {err}", absolute.display());
            }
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
}
