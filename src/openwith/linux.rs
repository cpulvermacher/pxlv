//! Applications from `.desktop` files, associated with file types as in
//! <https://specifications.freedesktop.org/mime-apps/latest/>.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::{Application, mime_types};
use crate::thumbs::file_uri;

/// Where applications are looked up.
#[derive(Clone, Debug, Default)]
pub struct Env {
    /// `$XDG_CONFIG_HOME`, `$XDG_CONFIG_DIRS`.
    pub config: Vec<PathBuf>,
    /// `$XDG_DATA_HOME`, `$XDG_DATA_DIRS`.
    pub data: Vec<PathBuf>,
    /// `$XDG_CURRENT_DESKTOP`, lower-case.
    pub desktops: Vec<String>,
    pub path: Vec<PathBuf>,
    /// Suffixes of localized keys, best first ("de_DE", "de").
    pub locales: Vec<String>,
}

impl Env {
    pub fn current() -> Env {
        let dirs = |var: &str, default: &str| -> Vec<PathBuf> {
            let v = std::env::var_os(var).filter(|v| !v.is_empty());
            std::env::split_paths(&v.unwrap_or_else(|| default.into()))
                .filter(|p| p.is_absolute())
                .collect()
        };
        let with_home = |home: Option<PathBuf>, rest: Vec<PathBuf>| -> Vec<PathBuf> {
            let mut out: Vec<PathBuf> = vec![];
            for d in home.into_iter().chain(rest) {
                if !out.contains(&d) {
                    out.push(d);
                }
            }
            out
        };
        let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
            .iter()
            .find_map(|v| std::env::var(v).ok().filter(|s| !s.is_empty()))
            .unwrap_or_default();
        Env {
            config: with_home(dirs::config_dir(), dirs("XDG_CONFIG_DIRS", "/etc/xdg")),
            data: with_home(
                dirs::data_dir(),
                dirs("XDG_DATA_DIRS", "/usr/local/share:/usr/share"),
            ),
            desktops: std::env::var("XDG_CURRENT_DESKTOP")
                .unwrap_or_default()
                .split(':')
                .filter(|s| !s.is_empty())
                .map(str::to_lowercase)
                .collect(),
            path: dirs("PATH", "/usr/local/bin:/usr/bin:/bin"),
            locales: locale_suffixes(&locale),
        }
    }

    fn has_program(&self, name: &OsStr) -> bool {
        let runnable = |p: &Path| {
            p.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        };
        if name.as_bytes().contains(&b'/') {
            runnable(Path::new(name))
        } else {
            !name.is_empty() && self.path.iter().any(|d| runnable(&d.join(name)))
        }
    }
}

/// "de_DE.UTF-8@euro" → "de_DE@euro", "de_DE", "de@euro", "de".
fn locale_suffixes(locale: &str) -> Vec<String> {
    let (rest, modifier) = match locale.split_once('@') {
        Some((r, m)) => (r, Some(m)),
        None => (locale, None),
    };
    let base = rest.split('.').next().unwrap_or_default();
    let lang = base.split('_').next().unwrap_or_default();
    let mut out: Vec<String> = vec![];
    for l in [base, lang] {
        for s in [modifier.map(|m| format!("{l}@{m}")), Some(l.to_string())]
            .into_iter()
            .flatten()
        {
            if !l.is_empty() && !out.contains(&s) {
                out.push(s);
            }
        }
    }
    out
}

/// The groups of a key file (`.desktop`, `mimeapps.list`).
type KeyFile = HashMap<String, HashMap<String, String>>;

fn parse_key_file(text: &str) -> KeyFile {
    let mut out = KeyFile::new();
    let mut group = None;
    for line in text.lines().map(str::trim) {
        if line.starts_with('#') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            group = Some(out.entry(name.to_string()).or_default());
        } else if let (Some(g), Some((k, v))) = (&mut group, line.split_once('=')) {
            g.entry(k.trim_end().to_string())
                .or_insert_with(|| v.trim_start().to_string());
        }
    }
    out
}

fn read_key_file(path: &Path) -> Option<KeyFile> {
    let data = std::fs::read(path).ok()?;
    Some(parse_key_file(&String::from_utf8_lossy(&data)))
}

/// Escapes of string values.
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(c) => out.extend(['\\', c]),
            None => out.push('\\'),
        }
    }
    out
}

/// Bytes of file arguments per process. Linux allows 2 MiB by default,
/// including the environment.
const MAX_ARGS: usize = 1 << 20;

/// What the files are passed as (`%f`, `%F`, `%u`, `%U`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileArg {
    uri: bool,
    many: bool,
}

/// An argument of the command line: text around at most one file code.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Arg {
    before: String,
    file: Option<FileArg>,
    after: String,
}

#[derive(Clone, Debug)]
pub struct Launcher {
    args: Vec<Arg>,
    dir: Option<PathBuf>,
}

/// Split an `Exec` value into (argument, was quoted).
fn split_exec(exec: &str) -> Option<Vec<(String, bool)>> {
    let mut out = vec![];
    let mut cur: Option<(String, bool)> = None;
    let mut in_quotes = false;
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                cur.get_or_insert_default().1 = true;
            }
            '\\' if in_quotes => cur.get_or_insert_default().0.push(chars.next()?),
            ' ' | '\t' | '\n' if !in_quotes => out.extend(cur.take()),
            c => cur.get_or_insert_default().0.push(c),
        }
    }
    if in_quotes {
        return None;
    }
    out.extend(cur);
    Some(out)
}

fn parse_exec(exec: &str, name: &str, icon: Option<&str>, file: &Path) -> Option<Vec<Arg>> {
    let mut out = vec![];
    let mut has_file = false;
    for (text, quoted) in split_exec(exec)? {
        if text == "%i" && !quoted {
            if let Some(icon) = icon.filter(|i| !i.is_empty()) {
                for s in ["--icon", icon] {
                    out.push(Arg {
                        before: s.into(),
                        file: None,
                        after: String::new(),
                    });
                }
            }
            continue;
        }
        let mut arg = Arg {
            before: String::new(),
            file: None,
            after: String::new(),
        };
        let mut dropped = false;
        let mut chars = text.chars();
        while let Some(c) = chars.next() {
            let mut add = |s: &str| match arg.file {
                None => arg.before.push_str(s),
                Some(_) => arg.after.push_str(s),
            };
            if c != '%' {
                add(c.encode_utf8(&mut [0; 4]));
                continue;
            }
            match chars.next()? {
                '%' => add("%"),
                'c' => add(name),
                'k' => add(&file.to_string_lossy()),
                code @ ('f' | 'F' | 'u' | 'U') => {
                    // Not allowed in quotes: a file name could end up in a
                    // shell command.
                    if quoted || has_file {
                        return None;
                    }
                    has_file = true;
                    arg.file = Some(FileArg {
                        uri: matches!(code, 'u' | 'U'),
                        many: matches!(code, 'F' | 'U'),
                    });
                }
                _ => dropped = true, // deprecated codes
            }
        }
        if !(dropped && arg.before.is_empty() && arg.file.is_none()) {
            out.push(arg);
        }
    }
    if out.first().is_none_or(|a| a.file.is_some()) {
        return None;
    }
    if !has_file {
        out.push(Arg {
            before: String::new(),
            file: Some(FileArg {
                uri: false,
                many: false,
            }),
            after: String::new(),
        });
    }
    Some(out)
}

impl Launcher {
    /// The files for each process.
    fn batches<'a>(&self, files: &'a [PathBuf]) -> Vec<&'a [PathBuf]> {
        if !self.args.iter().any(|a| a.file.is_some_and(|f| f.many)) {
            return files.chunks(1).collect();
        }
        let mut out = vec![];
        let (mut start, mut bytes) = (0, 0);
        for (i, p) in files.iter().enumerate() {
            // URIs take up to three bytes per byte, plus "file://"; the
            // terminator and the pointer in argv count too.
            let len = p.as_os_str().len() * 3 + 16;
            if bytes + len > MAX_ARGS && i > start {
                out.push(&files[start..i]);
                (start, bytes) = (i, 0);
            }
            bytes += len;
        }
        if start < files.len() {
            out.push(&files[start..]);
        }
        out
    }

    /// How many processes `open` starts.
    pub fn starts(&self, files: &[PathBuf]) -> usize {
        self.batches(files).len()
    }

    fn argv(&self, files: &[PathBuf]) -> Vec<OsString> {
        let mut out = vec![];
        for a in &self.args {
            let Some(f) = a.file else {
                out.push(a.before.clone().into());
                continue;
            };
            for p in files {
                let mut s = a.before.clone().into_bytes();
                if f.uri {
                    s.extend_from_slice(file_uri(p).as_bytes());
                } else {
                    s.extend_from_slice(p.as_os_str().as_bytes());
                }
                s.extend_from_slice(a.after.as_bytes());
                out.push(OsString::from_vec(s));
            }
        }
        out
    }

    /// Also returns how many of the files were passed on.
    pub fn open(&self, files: &[PathBuf]) -> (usize, Result<(), String>) {
        let mut opened = 0;
        for files in self.batches(files) {
            let argv = self.argv(files);
            let mut cmd = Command::new(&argv[0]);
            cmd.args(&argv[1..])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                // Ctrl+C in pxlv's terminal must not reach it.
                .process_group(0)
                // Tokens meant for pxlv itself.
                .env_remove("XDG_ACTIVATION_TOKEN")
                .env_remove("DESKTOP_STARTUP_ID");
            if let Some(d) = &self.dir {
                cmd.current_dir(d);
            }
            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => return (opened, Err(e.to_string())),
            };
            opened += files.len();
            // Reap it when it exits.
            let _ = std::thread::Builder::new()
                .name("child".into())
                .stack_size(64 << 10)
                .spawn(move || child.wait());
        }
        (opened, Ok(()))
    }
}

struct Entry {
    app: Application,
    mimes: Vec<String>,
}

fn list(value: &str) -> impl Iterator<Item = &str> {
    value.split(';').map(str::trim).filter(|s| !s.is_empty())
}

/// `None` if the application can't be offered.
fn read_entry(env: &Env, path: &Path) -> Option<Entry> {
    let mut file = read_key_file(path)?;
    let g = file.remove("Desktop Entry")?;
    let is = |k: &str| g.get(k).is_some_and(|v| v == "true");
    if g.get("Type").is_none_or(|t| t != "Application") || is("Hidden") || is("Terminal") {
        return None;
    }
    if let Some(t) = g.get("TryExec")
        && !env.has_program(OsStr::new(&unescape(t)))
    {
        return None;
    }
    let name = env
        .locales
        .iter()
        .find_map(|l| g.get(&format!("Name[{l}]")))
        .or_else(|| g.get("Name"))
        .map(|n| unescape(n))?;
    let icon = g.get("Icon").map(|i| unescape(i));
    let args = parse_exec(&unescape(g.get("Exec")?), &name, icon.as_deref(), path)?;
    if !env.has_program(OsStr::new(&args[0].before)) {
        return None;
    }
    let dir = g
        .get("Path")
        .filter(|p| !p.is_empty())
        .map(|p| unescape(p).into());
    Some(Entry {
        app: Application {
            name,
            default: false,
            launcher: Launcher { args, dir },
        },
        mimes: g
            .get("MimeType")
            .map_or_else(Vec::new, |m| list(m).map(str::to_string).collect()),
    })
}

/// (desktop file ID, path) of the files below `dir`, sorted by ID.
fn desktop_files(dir: &Path) -> Vec<(String, PathBuf)> {
    fn walk(dir: &Path, prefix: &str, depth: usize, out: &mut Vec<(String, PathBuf)>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let path = e.path();
            if name.ends_with(".desktop") {
                out.push((format!("{prefix}{name}"), path));
            } else if depth < 5 && path.is_dir() {
                walk(&path, &format!("{prefix}{name}-"), depth + 1, out);
            }
        }
    }
    let mut out = vec![];
    walk(dir, "", 0, &mut out);
    out.sort();
    out
}

/// A directory with associations, in order of precedence.
struct Dir {
    /// `$desktop-mimeapps.list` files: only defaults count.
    desktop_lists: Vec<KeyFile>,
    list: KeyFile,
    /// IDs of the applications whose desktop file in this directory counts.
    ids: Vec<String>,
}

struct Database {
    dirs: Vec<Dir>,
    apps: HashMap<String, Entry>,
}

impl Database {
    fn load(env: &Env) -> Database {
        let mut seen = HashSet::new();
        let mut apps = HashMap::new();
        let mut dirs = vec![];
        let data = env.data.iter().map(|d| (d.join("applications"), true));
        for (dir, is_data) in env.config.iter().map(|d| (d.clone(), false)).chain(data) {
            let mut ids = vec![];
            for (id, path) in is_data.then(|| desktop_files(&dir)).into_iter().flatten() {
                // Files in earlier directories hide this one, even if they
                // can't be offered themselves.
                if seen.insert(id.clone())
                    && let Some(e) = read_entry(env, &path)
                {
                    apps.insert(id.clone(), e);
                    ids.push(id);
                }
            }
            dirs.push(Dir {
                desktop_lists: env
                    .desktops
                    .iter()
                    .filter_map(|d| read_key_file(&dir.join(format!("{d}-mimeapps.list"))))
                    .collect(),
                list: read_key_file(&dir.join("mimeapps.list")).unwrap_or_default(),
                ids,
            });
        }
        Database { dirs, apps }
    }

    /// IDs of the applications for a type (given with its aliases), the
    /// default first.
    fn for_type(&self, mimes: &[&str]) -> Vec<&str> {
        let entries = |file: &KeyFile, group: &str| -> Vec<&str> {
            let Some(g) = file.get(group) else {
                return vec![];
            };
            let ids = mimes.iter().filter_map(|m| g.get(*m)).flat_map(|v| list(v));
            ids.filter_map(|id| self.apps.get_key_value(id).map(|(k, _)| k.as_str()))
                .collect()
        };
        let mut out: Vec<&str> = vec![];
        let mut removed = HashSet::new();
        for d in &self.dirs {
            let mut add = |id, removed: &HashSet<&str>| {
                if !removed.contains(id) && !out.contains(&id) {
                    out.push(id);
                }
            };
            for id in entries(&d.list, "Added Associations") {
                add(id, &removed);
            }
            removed.extend(entries(&d.list, "Removed Associations"));
            for id in &d.ids {
                if self.apps[id]
                    .mimes
                    .iter()
                    .any(|m| mimes.contains(&m.as_str()))
                {
                    add(id, &removed);
                }
            }
        }
        let default = self
            .dirs
            .iter()
            .flat_map(|d| d.desktop_lists.iter().chain([&d.list]))
            .find_map(|f| entries(f, "Default Applications").first().copied());
        if let Some(id) = default {
            out.retain(|i| *i != id);
            out.insert(0, id);
        }
        out
    }
}

pub fn applications(env: &Env, samples: &[PathBuf]) -> Vec<Application> {
    let db = Database::load(env);
    let mut types = samples.iter().map(|p| db.for_type(mime_types(p)));
    let Some(first) = types.next() else {
        return vec![];
    };
    let default = first.first().copied();
    let mut ids = first;
    for other in types {
        ids.retain(|id| other.contains(id));
    }
    ids.into_iter()
        .map(|id| Application {
            default: Some(id) == default,
            ..db.apps[id].app.clone()
        })
        .collect()
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A directory tree with applications, removed on drop.
    pub struct Apps {
        pub root: PathBuf,
    }

    impl Apps {
        pub fn new(tag: &str) -> Apps {
            let root = std::env::temp_dir().join(format!("pxlv-apps-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            for d in ["config", "home/applications", "sys/applications", "bin"] {
                std::fs::create_dir_all(root.join(d)).unwrap();
            }
            Apps { root }
        }

        pub fn env(&self) -> Env {
            Env {
                config: vec![self.root.join("config")],
                data: vec![self.root.join("home"), self.root.join("sys")],
                desktops: vec!["kde".into()],
                path: vec!["/usr/bin".into(), "/bin".into()],
                locales: vec!["de_DE".into(), "de".into()],
            }
        }

        pub fn write(&self, path: &str, text: &str) {
            let p = self.root.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }

        pub fn app(&self, path: &str, name: &str, exec: &str, mimes: &str) {
            self.write(
                path,
                &format!(
                    "[Desktop Entry]\nType=Application\nName={name}\nExec={exec}\nMimeType={mimes}\n"
                ),
            );
        }

        fn names(&self, files: &[&str]) -> Vec<String> {
            let files: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
            applications(&self.env(), &files)
                .into_iter()
                .map(|a| a.name)
                .collect()
        }
    }

    impl Drop for Apps {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn launcher(exec: &str) -> Launcher {
        Launcher {
            args: parse_exec(exec, "App", Some("icon"), Path::new("/a.desktop")).unwrap(),
            dir: None,
        }
    }

    fn argv(exec: &str) -> Vec<String> {
        let files = [PathBuf::from("/p/a b.jpg"), PathBuf::from("/p/c.jpg")];
        let argv = launcher(exec).argv(&files);
        argv.into_iter().map(|a| a.into_string().unwrap()).collect()
    }

    #[test]
    fn exec_arguments() {
        assert_eq!(argv("gimp %F"), ["gimp", "/p/a b.jpg", "/p/c.jpg"]);
        assert_eq!(
            argv("flatpak run @@u %U @@"),
            [
                "flatpak",
                "run",
                "@@u",
                "file:///p/a%20b.jpg",
                "file:///p/c.jpg",
                "@@"
            ]
        );
        assert_eq!(
            argv(r#""/opt/my \"app\"" -n %c %i 100%% %m --file=%F"#),
            [
                "/opt/my \"app\"",
                "-n",
                "App",
                "--icon",
                "icon",
                "100%",
                "--file=/p/a b.jpg",
                "--file=/p/c.jpg"
            ]
        );
        for bad in [
            "sh -c \"gimp %f\"",
            "x \"unclosed",
            "%f",
            "",
            "x %f %u",
            "x %",
        ] {
            assert!(parse_exec(bad, "", None, Path::new("/")).is_none(), "{bad}");
        }
    }

    #[test]
    fn number_of_starts() {
        let files: Vec<PathBuf> = (0..100_000)
            .map(|i| format!("/some/folder/with/pictures/{i:06}.jpg").into())
            .collect();
        assert_eq!(launcher("x %F").starts(&files[..20]), 1);
        assert_eq!(launcher("x %u").starts(&files[..20]), 20);
        assert_eq!(launcher("x").starts(&files[..3]), 3); // like %f
        // More than fit on one command line.
        for exec in ["true %F", "true %U"] {
            let l = launcher(exec);
            let batches = l.batches(&files);
            assert!(batches.len() > 1 && batches.len() < 20);
            assert_eq!(batches.concat(), files);
            assert_eq!(l.open(&files), (files.len(), Ok(())));
        }
    }

    #[test]
    fn locales() {
        assert_eq!(
            locale_suffixes("de_DE.UTF-8@euro"),
            ["de_DE@euro", "de_DE", "de@euro", "de"]
        );
        assert_eq!(locale_suffixes("C"), ["C"]);
        assert!(locale_suffixes("").is_empty());
    }

    #[test]
    fn associations() {
        let a = Apps::new("assoc");
        let both = "image/jpeg;image/png;";
        a.app("sys/applications/a.desktop", "A", "true %F", both);
        a.app("sys/applications/b.desktop", "B", "true %F", "image/jpeg");
        a.app("sys/applications/kde/c.desktop", "C", "true %F", both);
        a.app("sys/applications/d.desktop", "D", "true %F", "text/plain");
        a.app(
            "sys/applications/e.desktop",
            "E",
            "true %F",
            "image/x-ms-bmp",
        );
        assert_eq!(a.names(&["x.jpg"]), ["A", "B", "C"]);
        assert_eq!(a.names(&["x.JPEG", "x.png"]), ["A", "C"]);
        assert_eq!(a.names(&["x.bmp"]), ["E"]);
        assert!(a.names(&["x.webp"]).is_empty());

        a.write(
            "config/mimeapps.list",
            "[Added Associations]\nimage/jpeg=d.desktop;missing.desktop;\n\
             [Removed Associations]\nimage/jpeg=b.desktop\n\
             [Default Applications]\nimage/jpeg=missing.desktop;kde-c.desktop\n",
        );
        assert_eq!(a.names(&["x.jpg"]), ["C", "D", "A"]);
        // The desktop's own list comes first.
        a.write(
            "config/kde-mimeapps.list",
            "[Default Applications]\nimage/jpeg=a.desktop\n",
        );
        assert_eq!(a.names(&["x.jpg"]), ["A", "D", "C"]);
        let apps = applications(&a.env(), &["x.jpg".into()]);
        assert!(apps[0].default && !apps[1].default);
    }

    #[test]
    fn unusable_applications_are_left_out() {
        let a = Apps::new("unusable");
        let entry = |id: &str, extra: &str| {
            a.write(
                &format!("sys/applications/{id}.desktop"),
                &format!(
                    "# comment\n[Desktop Entry]\nType=Application\nName={id}\nName[de]={id}-de\n\
                     MimeType=image/png\n{extra}\n\n[Desktop Action x]\nName=other\nExec=false\n"
                ),
            );
        };
        entry("ok", "NoDisplay=true\nExec=true %f");
        entry("terminal", "Terminal=true\nExec=true %f");
        entry("tryexec", "TryExec=/no/such/program\nExec=true %f");
        entry("noexec", "Exec=no-such-program-xyz %f");
        entry("dbus", "DBusActivatable=true");
        entry("hidden", "Exec=true %f");
        a.write(
            "home/applications/hidden.desktop",
            "[Desktop Entry]\nHidden=true\n",
        );
        assert_eq!(a.names(&["x.png"]), ["ok-de"]);
    }
}
