//! The installed apps, what they open, and starting them.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::{config_dirs, data_dirs, ini, look, mime, ops, uri};

pub struct App {
    pub name: String,
    /// Such as "org.kde.kate.desktop".
    pub id: String,
}

/// What a .desktop file says.
struct Desktop {
    path: PathBuf,
    name: String,
    exec: String,
    dir: Option<PathBuf>,
    terminal: bool,
    /// Not meant to be chosen by people.
    quiet: bool,
}

impl Desktop {
    fn read(path: &Path) -> Option<Desktop> {
        let text = fs::read_to_string(path).ok()?;
        let get = |key: &str| ini(&text, "Desktop Entry", key).map(unescape);
        let yes = |key: &str| get(key).is_some_and(|v| v == "true");
        if yes("Hidden") || get("Type").is_some_and(|t| t != "Application") {
            return None;
        }
        if get("TryExec").is_some_and(|p| !p.is_empty() && find_program(OsStr::new(&p)).is_none()) {
            return None;
        }
        let exec = get("Exec").filter(|e| !e.is_empty())?;
        let name = get("Name").or_else(|| Some(path.file_stem()?.to_string_lossy().into_owned()))?;
        let dir = get("Path").filter(|p| !p.is_empty()).map(PathBuf::from);
        Some(Desktop { path: path.into(), name, exec, dir, terminal: yes("Terminal"), quiet: yes("NoDisplay") })
    }

    /// The app with this id. "kde-x.desktop" may also be "kde/x.desktop".
    fn find(id: &str) -> Option<Desktop> {
        Desktop::read(&desktop_file(id)?)
    }

    /// The commands that open these files: one for all, or one each.
    fn commands(&self, files: &[OsString]) -> Vec<Vec<OsString>> {
        let words = split(&self.exec);
        let many = words.iter().any(|w| w == "%F" || w == "%U") || files.is_empty();
        let none = !words.iter().any(|w| ["%f", "%F", "%u", "%U"].iter().any(|c| w.contains(c)));
        let sets: Vec<&[OsString]> = if many { vec![files] } else { files.chunks(1).collect() };
        sets.into_iter()
            .map(|files| {
                let mut out: Vec<OsString> = words.iter().flat_map(|w| self.fill(w, files)).collect();
                if none {
                    out.extend(files.iter().cloned());
                }
                out
            })
            .collect()
    }

    fn fill(&self, word: &str, files: &[OsString]) -> Vec<OsString> {
        let address = |f: &OsString| match f.as_bytes().first() {
            Some(b'/') => OsString::from(uri(Path::new(f))),
            _ => f.clone(), // a web address
        };
        match word {
            "%F" | "%f" => return files.to_vec(),
            "%U" | "%u" => return files.iter().map(address).collect(),
            "%i" => return Vec::new(),
            _ => {}
        }
        let mut out = OsString::new();
        let mut parts = word.split('%');
        out.push(parts.next().unwrap_or_default());
        while let Some(part) = parts.next() {
            let mut letters = part.chars();
            match letters.next() {
                None => {
                    // "%%" is a percent sign.
                    out.push("%");
                    out.push(parts.next().unwrap_or_default());
                    continue;
                }
                Some('f' | 'F') => out.push(files.first().cloned().unwrap_or_default()),
                Some('u' | 'U') => out.push(files.first().map(address).unwrap_or_default()),
                Some('c') => out.push(&self.name),
                Some('k') => out.push(&self.path),
                Some(_) => {}
            }
            out.push(letters.as_str());
        }
        vec![out]
    }

    fn start(&self, files: &[OsString], dir: &Path) -> bool {
        let dir = self.dir.as_deref().unwrap_or(dir);
        let commands = self.commands(files);
        !commands.is_empty()
            && commands.into_iter().fold(true, |good, command| {
                let command = match (self.terminal, terminal()) {
                    (false, _) => command,
                    (true, Some(t)) => t.running(command),
                    (true, None) => return false,
                };
                spawn(&command, dir) && good
            })
    }
}

/// Where the file of an app is.
pub fn desktop_file(id: &str) -> Option<PathBuf> {
    if id.contains('/') || !id.ends_with(".desktop") {
        return None;
    }
    let names = std::iter::once(id.to_string()).chain(id.match_indices('-').map(|(i, _)| format!("{}/{}", id[..i].replace('-', "/"), &id[i + 1..])));
    let names: Vec<_> = names.collect();
    data_dirs().iter().find_map(|d| names.iter().map(|n| d.join("applications").join(n)).find(|p| p.is_file()))
}

/// The escapes of values in .desktop files.
fn unescape(text: &str) -> String {
    let mut out = String::new();
    let mut letters = text.chars();
    while let Some(c) = letters.next() {
        match c {
            '\\' => match letters.next() {
                Some('s') => out.push(' '),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(other) => out.extend(['\\', other]),
                None => out.push('\\'),
            },
            _ => out.push(c),
        }
    }
    out
}

/// Splits a command into words. No shell ever sees it.
fn split(exec: &str) -> Vec<String> {
    let mut words = Vec::new();
    let (mut word, mut quoted): (Option<String>, bool) = (None, false);
    let mut letters = exec.chars();
    while let Some(c) = letters.next() {
        match c {
            '"' => {
                quoted = !quoted;
                word.get_or_insert_default();
            }
            '\\' if quoted => word.get_or_insert_default().extend(letters.next()),
            ' ' | '\t' | '\n' if !quoted => words.extend(word.take()),
            _ => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    words
}

// ---- who opens what --------------------------------------------------------

/// The lists of chosen apps, the most important first.
pub fn lists() -> Vec<PathBuf> {
    let desktops = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_lowercase();
    let names: Vec<String> = desktops
        .split(':')
        .filter(|d| !d.is_empty() && !d.contains('/'))
        .map(|d| format!("{d}-mimeapps.list"))
        .chain(["mimeapps.list".into()])
        .collect();
    let dirs = config_dirs().into_iter().chain(data_dirs().into_iter().map(|d| d.join("applications")));
    dirs.flat_map(|d| names.iter().map(move |n| d.join(n)).collect::<Vec<_>>()).collect()
}

fn ids(text: &str, group: &str, kind: &str) -> Vec<String> {
    ini(text, group, kind).map_or_else(Vec::new, |v| v.split(';').map(str::trim).filter(|i| !i.is_empty()).map(String::from).collect())
}

/// Everything that says who opens what, read once for each question.
struct Links {
    lists: Vec<String>,
    /// What the apps say themselves, one text for each folder of apps.
    caches: Vec<String>,
}

impl Links {
    fn read() -> Links {
        let lists = lists().iter().filter_map(|p| fs::read_to_string(p).ok()).collect();
        let caches = data_dirs().into_iter().map(|d| d.join("applications")).map(|d| {
            fs::read_to_string(d.join("mimeinfo.cache")).unwrap_or_else(|_| scan(&d))
        });
        Links { lists, caches: caches.collect() }
    }

    /// The chosen apps for a type, then the others.
    fn for_type(&self, kind: &str) -> (Vec<String>, Vec<String>) {
        let mut chosen = Vec::new();
        let mut removed: Vec<String> = Vec::new();
        let mut others = Vec::new();
        for list in &self.lists {
            chosen.extend(ids(list, "Default Applications", kind));
        }
        for list in &self.lists {
            others.extend(ids(list, "Added Associations", kind).into_iter().filter(|i| !removed.contains(i)));
            removed.extend(ids(list, "Removed Associations", kind));
        }
        for cache in &self.caches {
            others.extend(ids(cache, "MIME Cache", kind).into_iter().filter(|i| !removed.contains(i)));
        }
        (chosen, others)
    }
}

/// What "mimeinfo.cache" would say, for a folder without one.
fn scan(dir: &Path) -> String {
    let mut out = String::from("[MIME Cache]\n");
    let mut found: std::collections::BTreeMap<String, String> = Default::default();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".desktop") {
            continue;
        }
        let text = fs::read_to_string(entry.path()).unwrap_or_default();
        for kind in ids(&text, "Desktop Entry", "MimeType") {
            found.entry(kind).or_default().push_str(&format!("{name};"));
        }
    }
    for (kind, apps) in found {
        out.push_str(&format!("{kind}={apps}\n"));
    }
    out
}

/// The app that opens a type, such as "inode/directory".
pub fn default_for(kind: &str) -> Option<String> {
    let links = Links::read();
    let (chosen, others) = links.for_type(kind);
    chosen.into_iter().chain(others).find(|id| Desktop::find(id).is_some())
}

/// Apps that open these types, the best first.
fn for_types(kinds: &[String]) -> Vec<(App, Desktop)> {
    let links = Links::read();
    let mut found: Vec<(App, Desktop)> = Vec::new();
    for kind in kinds {
        let (chosen, others) = links.for_type(kind);
        let mark = |list: Vec<String>, picked| list.into_iter().map(move |id| (id, picked));
        for (id, picked) in mark(chosen, true).chain(mark(others, false)) {
            if found.iter().any(|(a, _)| a.id == id) {
                continue;
            }
            if let Some(d) = Desktop::find(&id).filter(|d| picked || !d.quiet) {
                found.push((App { name: d.name.clone(), id }, d));
            }
        }
    }
    found
}

/// The apps that say they can open this, with the default one first.
pub fn apps_for(path: &Path) -> Vec<App> {
    let kind = mime::of(path);
    let ours = kind == mime::FOLDER;
    for_types(&mime::family(&kind)).into_iter().map(|(app, _)| app).filter(|a| !ours || a.id != crate::folders::ID).collect()
}

/// Opens files with an app from `apps_for`.
pub fn open_with(id: &str, paths: &[PathBuf]) -> bool {
    let Some(first) = paths.first() else { return false };
    let files: Vec<OsString> = paths.iter().map(|p| p.clone().into()).collect();
    Desktop::find(id).is_some_and(|d| d.start(&files, first.parent().unwrap_or(first)))
}

/// Opens a file or web address with its default app.
pub fn open(file: &Path, dir: &Path) -> bool {
    let text = file.to_string_lossy();
    let kinds = match text.split_once("://") {
        Some((scheme @ ("https" | "http"), _)) => vec![format!("x-scheme-handler/{scheme}")],
        _ => mime::family(&mime::of(file)),
    };
    for_types(&kinds).iter().any(|(_, d)| d.start(&[file.into()], dir))
}

// ---- starting --------------------------------------------------------------

/// Finds a program the way a shell does.
pub fn find_program(name: &OsStr) -> Option<PathBuf> {
    let good = |p: &Path| p.is_file() && ops::c_path(p).is_ok_and(|p| unsafe { libc::access(p.as_ptr(), libc::X_OK) } == 0);
    if name.as_bytes().contains(&b'/') {
        return Some(PathBuf::from(name)).filter(|p| good(p));
    }
    if name.is_empty() {
        return None;
    }
    let path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/local/bin:/usr/bin".into());
    std::env::split_paths(&path).map(|d| d.join(name)).find(|p| good(p))
}

/// Starts a program that lives on by itself, with nothing of ours open.
pub fn spawn(command: &[OsString], dir: &Path) -> bool {
    let Some((program, args)) = command.split_first() else { return false };
    let Some(program) = find_program(program) else { return false };
    let mut c = Command::new(program);
    c.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if dir.is_dir() {
        c.current_dir(dir).env("PWD", dir);
    }
    // A child of a child belongs to the system, which cleans up after it.
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            match libc::fork() {
                0 => Ok(()),
                -1 => Err(std::io::Error::last_os_error()),
                _ => libc::_exit(0),
            }
        });
    }
    match c.spawn() {
        Ok(mut child) => {
            let _ = child.wait(); // only for the short-lived one between
            true
        }
        Err(_) => false,
    }
}

pub struct Terminal {
    program: PathBuf,
    /// What tells it the folder, if it doesn't simply start where we say.
    folder: &'static str,
    /// What comes before a command to run.
    run: &'static [&'static str],
}

const TERMINALS: [(&str, &str, &[&str]); 18] = [
    ("foot", "", &[]),
    ("konsole", "--workdir=", &["-e"]),
    ("kitty", "", &[]),
    ("alacritty", "", &["-e"]),
    ("ghostty", "--working-directory=", &["-e"]),
    ("wezterm", "", &["start", "--"]),
    ("ptyxis", "--working-directory=", &["--"]),
    ("kgx", "--working-directory=", &["--"]),
    ("gnome-terminal", "--working-directory=", &["--"]),
    ("xfce4-terminal", "--working-directory=", &["-x"]),
    ("tilix", "--working-directory=", &["-e"]),
    ("terminator", "--working-directory=", &["-x"]),
    ("lxqt-terminal", "--workdir=", &["-e"]),
    ("qterminal", "--workdir=", &["-e"]),
    ("mate-terminal", "--working-directory=", &["-x"]),
    ("st", "", &["-e"]),
    ("urxvt", "", &["-e"]),
    ("xterm", "", &["-e"]),
];

/// The terminal the person chose, or else one that is installed.
pub fn terminal() -> Option<Terminal> {
    let chosen = std::env::var_os("TERMINAL").into_iter().chain(look::kde("General", "TerminalApplication").map(OsString::from));
    let usual = TERMINALS.iter().map(|t| OsString::from(t.0));
    chosen.chain(usual).find_map(|name| {
        let name = split(&name.to_string_lossy()).into_iter().next()?;
        let program = find_program(OsStr::new(&name))?;
        let known = program.file_name().and_then(|n| TERMINALS.iter().find(|t| n == t.0));
        let (folder, run) = known.map_or(("", &["-e"][..]), |t| (t.1, t.2));
        Some(Terminal { program, folder, run })
    })
}

impl Terminal {
    fn running(self, command: Vec<OsString>) -> Vec<OsString> {
        let mut all = vec![self.program.into_os_string()];
        all.extend(self.run.iter().map(OsString::from));
        all.extend(command);
        all
    }

    pub fn open(self, dir: &Path) -> bool {
        let mut all = vec![self.program.into_os_string()];
        if !self.folder.is_empty() {
            let folder = [self.folder.as_bytes(), dir.as_os_str().as_bytes()].concat();
            all.push(OsString::from_vec(folder));
        }
        spawn(&all, dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(exec: &str) -> Desktop {
        Desktop { path: "/x/a.desktop".into(), name: "My App".into(), exec: exec.into(), dir: None, terminal: false, quiet: false }
    }
    fn lines(exec: &str, files: &[&str]) -> Vec<String> {
        let files: Vec<OsString> = files.iter().map(OsString::from).collect();
        app(exec).commands(&files).iter().map(|c| c.iter().map(|w| w.to_string_lossy()).collect::<Vec<_>>().join("|")).collect()
    }

    #[test]
    fn commands_of_apps() {
        assert_eq!(lines("a --x %F", &["/1 2", "/$(b)"]), ["a|--x|/1 2|/$(b)"]);
        assert_eq!(lines("a %U", &["/1 2%", "https://x/?a b"]), ["a|file:///1%202%25|https://x/?a b"]);
        assert_eq!(lines("a %f", &["/1", "/2"]), ["a|/1", "a|/2"]);
        assert_eq!(lines("a --file=%f -n %c %i 100%% %k", &["/1"]), ["a|--file=/1|-n|My App|100%|/x/a.desktop"]);
        assert_eq!(lines(r#""/opt/my app/x" "a\"b\$" ''"#, &["/1"]), [r#"/opt/my app/x|a"b$|''|/1"#]);
        assert_eq!(lines("a %u", &[]), ["a"]);
        assert_eq!(unescape(r"a\sb\\c\q"), r"a b\c\q");
    }

    #[test]
    fn starts_without_a_shell_or_zombies() {
        let d = std::env::temp_dir().join(format!("ledge-spawn-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let words = |w: &[&str]| w.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(spawn(&words(&["touch", "a; b $HOME"]), &d));
        assert!(!spawn(&words(&["no-such-program-x"]), &d) && !spawn(&[], &d));
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(d.join("a; b $HOME").exists());
        let children = fs::read_to_string(format!("/proc/self/task/{}/children", unsafe { libc::gettid() })).unwrap_or_default();
        assert_eq!(children.trim(), "");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn apps_here() {
        println!("folders: {:?}, terminal {:?}", default_for("inode/directory"), terminal().map(|t| t.program));
        for a in apps_for(Path::new("/etc/fstab")) {
            println!("{} = {}", a.id, a.name);
        }
        assert!(desktop_file("../x.desktop").is_none() && desktop_file("nothing-here.desktop").is_none());
    }
}
