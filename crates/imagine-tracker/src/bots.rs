//! IMAGINATION's bots, run from the Bots page.
//!
//! IMAGINATION (github.com/tcadamson/IMAGINATION, MIT launcher, closed bot bundle) runs each bot in a worker process: its
//! own program started again with `--worker <bundle file> <bot> <client pid> <options as JSON>`. The worker prints one
//! line of JSON per log record (`{"kind":"log","name","level","created","message","exc"}`) or printed line
//! (`{"kind":"print","text"}`), and its exit code says how the bot ended (0 finished, 1 stopped for a reason it logged,
//! 2 Ctrl+C, 3 not started, 4 crashed). BABEL starts that same worker, so the bundle is never loaded into BABEL and
//! never shipped with it: the player installs IMAGINATION, which keeps itself and its bundle up to date.
//!
//! - The program: the player's IMAGINATION.exe (the release), or a source checkout (`main.py` with `.venv`). Picked once
//!   on the page (setting `Imagination`), else looked for in a few usual places.
//! - The bots and their options: IMAGINATION's catalog, `<user dir>\resources\bots.json` (user dir:
//!   `IMAGINATION_USER_DIRECTORY`, as IMAGINATION reads it, else `%LOCALAPPDATA%\IMAGINATION`). It names the bundle by
//!   its sha256; the bundle is `resources\bundles\<sha256>.*`, checked like IMAGINATION checks it.
//! - Stop: the worker stops cleanly on Ctrl+C. BABEL has no console, so it starts itself again with [`CTRL_C_FLAG`]:
//!   that helper attaches to the worker's (hidden) console and sends Ctrl+C there. A worker still running 10 seconds
//!   later is ended with its child processes, as IMAGINATION does.
//!
//! One bot at a time. Nothing here writes files; the bot itself acts in the game (players' choice, like running
//! IMAGINATION). The log keeps only that a run started and how it ended, never its options or output.

use anyhow::Result;
use imagine::user_error;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Read};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// `BABEL.exe --imagination-ctrl-c <pid>`: send Ctrl+C to the console of process `pid`, then exit (see [`send_ctrl_c`]).
pub const CTRL_C_FLAG: &str = "--imagination-ctrl-c";

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// how long a worker has after Ctrl+C before it is ended (IMAGINATION's own `_STOP_SECONDS`)
const STOP_SECONDS: u64 = 10;
/// output lines kept for the page; older ones are dropped (the page only shows the latest anyway)
const MAX_LINES: usize = 4000;

// ====================================================================================================================
// Where IMAGINATION is
// ====================================================================================================================

/// How to start IMAGINATION: the program and the arguments before `--worker`.
#[derive(Clone, Debug)]
pub struct Program {
    /// what the player picked or what was found (the exe, or the checkout's main.py)
    pub path: PathBuf,
    /// "exe" (the release) or "source" (a checkout run with its .venv)
    pub kind: &'static str,
    exe: PathBuf,
    args: Vec<PathBuf>,
    dir: PathBuf,
}

/// IMAGINATION from `path`: its exe, its main.py, or the folder holding either. None when it isn't there.
pub fn program_at(path: &Path) -> Option<Program> {
    let is = |p: &Path, name: &str| p.file_name().is_some_and(|f| f.to_string_lossy().eq_ignore_ascii_case(name));
    if path.is_file() && path.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe")) {
        let dir = path.parent()?.to_path_buf();
        return Some(Program { path: path.to_path_buf(), kind: "exe", exe: path.to_path_buf(), args: Vec::new(), dir });
    }
    if path.is_file() && is(path, "main.py") {
        let dir = path.parent()?.to_path_buf();
        let python = dir.join(".venv").join("Scripts").join("python.exe");
        if !python.is_file() || !dir.join("core").join("worker.py").is_file() {
            return None;
        }
        return Some(Program { path: path.to_path_buf(), kind: "source", exe: python, args: vec![path.to_path_buf()], dir });
    }
    if path.is_dir() {
        return program_at(&path.join("IMAGINATION.exe")).or_else(|| program_at(&path.join("main.py")));
    }
    None
}

/// Where IMAGINATION was found without being picked: "running", "log" (IMAGINATION's own log) or "folder".
pub type Found = (Program, &'static str);

/// IMAGINATION without a picked path, in this order: the IMAGINATION.exe that is running now (wherever it was
/// extracted), the program IMAGINATION's own log last started a bot with, then the usual folders.
pub fn find_program() -> Option<Found> {
    running_program().map(|p| (p, "running"))
        .or_else(|| logged_program().map(|p| (p, "log")))
        .or_else(|| folder_program().map(|p| (p, "folder")))
}

/// Whether IMAGINATION runs from inside its zip (Explorer's "open the zip, run the exe" copies it to a Temp folder that
/// goes away): it has to be extracted first.
pub fn in_zip(p: &Program) -> bool {
    p.path.to_string_lossy().to_ascii_lowercase().contains(".zip\\")
}

/// The program to use: the picked one while it is still there, else the one found (a picked IMAGINATION that was
/// moved or deleted is looked for again).
pub fn program_for(picked: Option<&str>) -> Option<Found> {
    picked.filter(|p| !p.trim().is_empty()).and_then(|p| program_at(Path::new(p))).map(|p| (p, "picked")).or_else(find_program)
}

/// The running IMAGINATION: a process whose program is called IMAGINATION...exe (the release, renamed or not).
/// Its workers run the same exe, so any of them gives the same path.
fn running_program() -> Option<Program> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
    use windows::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};
    let mut pids = Vec::new();
    // SAFETY: Toolhelp snapshot walk with a correctly sized entry; the handle is closed at the end.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            let exe = String::from_utf16_lossy(&e.szExeFile[..len]).to_ascii_uppercase();
            if exe.starts_with("IMAGINATION") && exe.ends_with(".EXE") {
                pids.push(e.th32ProcessID);
            }
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    pids.into_iter().find_map(|pid| {
        // SAFETY: the limited query right only reads the program's path; the handle is closed.
        let path = unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut buf = vec![0u16; 32768];
            let mut n = buf.len() as u32;
            let r = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut n);
            let _ = CloseHandle(h);
            r.ok()?;
            PathBuf::from(String::from_utf16_lossy(&buf[..n as usize]))
        };
        program_at(&path)
    })
}

/// The program in IMAGINATION's own log (`<user dir>\IMAGINATION.log`): every bot it starts is logged as
/// `starting worker: <exe> --worker ...` (or `<python.exe> <main.py> --worker ...` from a checkout). The latest one
/// that is still there. Only the end of the log is read (it grows to megabytes).
fn logged_program() -> Option<Program> {
    let file = user_dir()?.join("IMAGINATION.log");
    let mut f = std::fs::File::open(&file).ok()?;
    let len = f.metadata().ok()?.len();
    const TAIL: u64 = 4 << 20;
    if len > TAIL {
        use std::io::Seek;
        f.seek(std::io::SeekFrom::Start(len - TAIL)).ok()?;
    }
    let mut bytes = Vec::new();
    f.read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    text.lines().rev().filter_map(worker_path_in).find_map(|p| program_at(&p))
}

/// The program in one `starting worker: ...` line of IMAGINATION's log: the exe, or a checkout's main.py.
fn worker_path_in(line: &str) -> Option<PathBuf> {
    let (_, rest) = line.split_once("starting worker: ")?;
    let cmd = rest.split_once(" --worker").map(|(c, _)| c.trim())?;
    let lower = cmd.to_ascii_lowercase();
    // a checkout: "<...\python.exe> <...\main.py>"
    let path = match lower.find(".exe ") {
        Some(i) if lower.ends_with("main.py") => &cmd[i + 5..],
        _ => cmd,
    };
    Some(PathBuf::from(path.trim().trim_matches('"')))
}

#[cfg(test)]
mod find_tests {
    use super::*;

    #[test]
    fn worker_line_release_and_checkout() {
        let rel = r#"2026-12-01 10:00:00,000 DEBUG   core.bundle: starting worker: D:\My Games\IMAGINATION\IMAGINATION.exe --worker C:\x\b.pyd rebirth 1 "{}""#;
        assert_eq!(worker_path_in(rel), Some(PathBuf::from(r"D:\My Games\IMAGINATION\IMAGINATION.exe")));
        let src = r#"2026-11-19 16:19:17,209 DEBUG   core.bundle: starting worker: C:\r\IMAGINATION\.venv\Scripts\python.exe C:\r\IMAGINATION\main.py --worker C:\x\b.pyd rebirth 1 "{}""#;
        assert_eq!(worker_path_in(src), Some(PathBuf::from(r"C:\r\IMAGINATION\main.py")));
        assert_eq!(worker_path_in("2026-11-19 INFO __main__: Done"), None);
    }

    /// Run by hand with a program called IMAGINATION.exe running (any exe copied under that name will do).
    #[test]
    #[ignore]
    fn finds_running() {
        let p = running_program().expect("no IMAGINATION.exe running");
        println!("running: {}", p.path.display());
        println!("found: {:?}", find_program().map(|(p, how)| (p.path, how)));
    }
}

/// A Windows "known folder" (Desktop, Downloads, Documents: OneDrive can move them away from the user's folder).
fn known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{SHGetKnownFolderPath, KF_FLAG_DEFAULT};
    // SAFETY: the returned string is freed with CoTaskMemFree, as SHGetKnownFolderPath asks.
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.as_ptr() as *const _));
        s.map(PathBuf::from)
    }
}

/// IMAGINATION in one of the usual places: a folder named IMAGINATION... on the Desktop, in Downloads, Documents or a
/// repos folder (where Windows really keeps them, and under the user's folder), in %LOCALAPPDATA%\Programs, or at the
/// top of a drive (also one folder deeper, as a zip extracted into its own folder leaves it).
fn folder_program() -> Option<Program> {
    use windows::Win32::UI::Shell::{FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads};
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from);
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let mut bases: Vec<PathBuf> = Vec::new();
    for id in [&FOLDERID_Desktop, &FOLDERID_Downloads, &FOLDERID_Documents] {
        if let Some(d) = known_folder(id) {
            bases.push(d);
        }
    }
    if let Some(d) = known_folder(&windows::Win32::UI::Shell::FOLDERID_Documents) {
        bases.push(d.join("repos"));
        bases.push(d.join("GitHub"));
    }
    if let Some(h) = &home {
        for sub in ["Desktop", "Downloads", "Documents", "Documents\\repos", "Documents\\GitHub", "source\\repos", "repos"] {
            bases.push(h.join(sub));
        }
    }
    if let Some(l) = &local {
        bases.push(l.join("Programs"));
    }
    // the top of each local disk (not network or removable drives: they can take long to answer)
    for drive in b'C'..=b'Z' {
        let root = format!("{}:\\", drive as char);
        // SAFETY: a NUL-terminated drive root; only asks its type.
        let fixed = unsafe { windows::Win32::Storage::FileSystem::GetDriveTypeW(&windows::core::HSTRING::from(root.as_str())) } == 3; // DRIVE_FIXED
        if fixed {
            bases.push(PathBuf::from(root));
        }
    }
    let mut seen = std::collections::HashSet::new();
    bases.retain(|b| seen.insert(b.to_string_lossy().to_ascii_lowercase()));
    let named = |p: &Path| p.file_name().is_some_and(|f| f.to_string_lossy().to_ascii_uppercase().starts_with("IMAGINATION"));
    for base in bases {
        let Ok(rd) = std::fs::read_dir(&base) else { continue };
        let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir() && named(p)).collect();
        dirs.sort();
        for d in dirs {
            if let Some(p) = program_at(&d) {
                return Some(p);
            }
            let Ok(inner) = std::fs::read_dir(&d) else { continue };
            for e in inner.flatten() {
                let p = e.path();
                if p.is_dir() && named(&p) {
                    if let Some(found) = program_at(&p) {
                        return Some(found);
                    }
                }
            }
        }
    }
    None
}

/// IMAGINATION's own folder: `IMAGINATION_USER_DIRECTORY` if set (as IMAGINATION reads it), else %LOCALAPPDATA%\IMAGINATION.
pub fn user_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("IMAGINATION_USER_DIRECTORY").filter(|d| !d.is_empty()) {
        return Some(std::path::absolute(PathBuf::from(&d)).unwrap_or_else(|_| PathBuf::from(d)));
    }
    std::env::var_os("LOCALAPPDATA").map(|l| PathBuf::from(l).join("IMAGINATION"))
}

// ====================================================================================================================
// The catalog: the bots and their options
// ====================================================================================================================

/// The installed catalog and the bundle it names.
pub struct Catalog {
    /// `bots` from bots.json as it is: { bot: { help, options: { name: { type, default?, min?, max?, help?, hidden? } }, extra? } }
    pub bots: Map<String, Value>,
    pub bundle: PathBuf,
}

/// Read the catalog. Err(text for the page) when it isn't there or its bundle isn't installed.
pub fn load_catalog() -> std::result::Result<Catalog, String> {
    let dir = user_dir().ok_or("Windows didn't say where the local app data folder is.")?;
    let file = dir.join("resources").join("bots.json");
    let text = std::fs::read_to_string(&file)
        .map_err(|_| format!("IMAGINATION's list of bots isn't there ({}). Start IMAGINATION once: it downloads the bots.", file.display()))?;
    let data: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|_| format!("IMAGINATION's list of bots ({}) couldn't be read.", file.display()))?;
    let sha = data.get("bundle").and_then(Value::as_str).unwrap_or_default().to_ascii_lowercase();
    let bots = data.get("bots").and_then(Value::as_object).cloned().ok_or_else(|| format!("IMAGINATION's list of bots ({}) has no bots in it.", file.display()))?;
    let bundles = dir.join("resources").join("bundles");
    let bundle = std::fs::read_dir(&bundles)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.file_stem().is_some_and(|s| s.to_string_lossy().eq_ignore_ascii_case(&sha)))
        .find(|p| std::fs::read(p).map(|b| hex(&Sha256::digest(&b)) == sha).unwrap_or(false))
        .ok_or("IMAGINATION's bots aren't installed yet. Start IMAGINATION once (or type update in it): it downloads them.")?;
    Ok(Catalog { bots, bundle })
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The options to send, built like IMAGINATION's console does: every option the catalog declares, by name, of its
/// type, with its default filled in; `extra` (the bots that take undeclared options) as a list of typed words.
fn build_options(spec: &Value, given: &Value, extra: &Value) -> Result<Map<String, Value>> {
    let mut out = Map::new();
    let empty = Map::new();
    let declared = spec.get("options").and_then(Value::as_object).unwrap_or(&empty);
    for (name, o) in declared {
        let ty = o.get("type").and_then(Value::as_str).unwrap_or("str");
        let shown = format!("--{}", name.replace('_', "-"));
        let v = given.get(name).filter(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.trim().is_empty()));
        let value = match (ty, v) {
            ("bool", v) => Value::Bool(v.is_some_and(|v| v.as_bool().unwrap_or_else(|| v.as_str().is_some_and(|s| s == "true")))),
            (_, None) => match o.get("default") {
                Some(d) => d.clone(),
                None => return Err(user_error(format!("Fill in {shown}."))),
            },
            ("int", Some(v)) => {
                let n = v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
                    .ok_or_else(|| user_error(format!("{shown} takes a whole number.")))?;
                check_range(&shown, n as f64, o)?;
                json!(n)
            }
            ("float", Some(v)) => {
                let n = v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok())).filter(|n| n.is_finite())
                    .ok_or_else(|| user_error(format!("{shown} takes a number.")))?;
                check_range(&shown, n, o)?;
                json!(n)
            }
            (_, Some(v)) => Value::String(v.as_str().map(|s| s.trim().to_string()).unwrap_or_else(|| v.to_string())),
        };
        out.insert(name.clone(), value);
    }
    if spec.get("extra").and_then(Value::as_bool) == Some(true) {
        let words: Vec<Value> = extra.as_array().map(|a| a.iter().filter_map(Value::as_str).map(|s| json!(s)).collect()).unwrap_or_default();
        out.insert("extra".to_string(), Value::Array(words));
    }
    Ok(out)
}

fn check_range(shown: &str, n: f64, o: &Value) -> Result<()> {
    if let Some(min) = o.get("min").and_then(Value::as_f64) {
        if n < min {
            return Err(user_error(format!("{shown} is at least {min}.")));
        }
    }
    if let Some(max) = o.get("max").and_then(Value::as_f64) {
        if n > max {
            return Err(user_error(format!("{shown} is at most {max}.")));
        }
    }
    Ok(())
}

// ====================================================================================================================
// A run
// ====================================================================================================================

#[derive(Default)]
struct Output {
    lines: Vec<Value>,
    /// the number of lines dropped from the front (so the page's `from` keeps counting)
    dropped: usize,
    /// the last error-level line, for the result
    error: Option<String>,
    /// output streams still being read
    open: u8,
}

impl Output {
    fn push(&mut self, line: Value) {
        self.lines.push(line);
        if self.lines.len() > MAX_LINES {
            let cut = self.lines.len() - MAX_LINES;
            self.lines.drain(..cut);
            self.dropped += cut;
        }
    }
}

struct Run {
    seq: u64,
    bot: String,
    client: u32,
    child: Child,
    out: Arc<Mutex<Output>>,
    started: Instant,
    stop_asked: Option<Instant>,
    killed: bool,
    /// how it ended (exit code name), once it has and its output is all in
    ended: Option<&'static str>,
    exited_at: Option<Instant>,
}

#[derive(Default)]
pub struct Bots {
    run: Mutex<Option<Run>>,
    seq: Mutex<u64>,
    /// the exe that sends Ctrl+C (None: this one, BABEL.exe; the tests name it)
    helper: Option<PathBuf>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// One line of the worker's output, for the page: { kind: log|print|raw, level (log: 10 debug .. 50 critical), text }.
fn parse_line(line: &str) -> Value {
    match serde_json::from_str::<Value>(line) {
        Ok(Value::Object(m)) if m.get("kind").and_then(Value::as_str) == Some("print") => {
            json!({ "kind": "print", "text": m.get("text").and_then(Value::as_str).unwrap_or_default() })
        }
        Ok(Value::Object(m)) if m.get("kind").and_then(Value::as_str) == Some("log") => {
            let level = m.get("level").and_then(Value::as_i64).unwrap_or(20);
            let mut text = m.get("message").and_then(Value::as_str).unwrap_or_default().to_string();
            if let Some(exc) = m.get("exc").and_then(Value::as_str).filter(|e| !e.is_empty()) {
                text = format!("{text}\n{}", exc.trim_end());
            }
            json!({ "kind": "log", "level": level, "text": text })
        }
        Ok(Value::Object(m)) if m.get("kind").and_then(Value::as_str) == Some("names") => Value::Null,
        // not the worker's own (a native crash, Python's own error before the worker took over its output)
        _ => json!({ "kind": "raw", "level": 40, "text": line }),
    }
}

fn read_stream(stream: impl Read + Send + 'static, out: Arc<Mutex<Output>>) {
    std::thread::spawn(move || {
        let mut r = BufReader::new(stream);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match r.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let text = String::from_utf8_lossy(&buf);
                    let text = text.trim_end_matches(['\r', '\n']);
                    if text.is_empty() {
                        continue;
                    }
                    let line = parse_line(text);
                    if line.is_null() {
                        continue;
                    }
                    let mut o = lock(&out);
                    if line.get("level").and_then(Value::as_i64).unwrap_or(0) >= 40 {
                        o.error = line.get("text").and_then(Value::as_str).and_then(|t| t.lines().last()).map(str::to_string);
                    }
                    o.push(line);
                }
            }
        }
        lock(&out).open -= 1;
    });
}

fn exit_name(code: Option<i32>) -> &'static str {
    match code {
        Some(0) => "finished",
        Some(1) => "stopped",
        Some(2) => "aborted",
        Some(3) => "notStarted",
        _ => "crashed",
    }
}

/// End `pid` and every process it started (the source checkout's python.exe starts the real interpreter as its child).
fn kill_tree(pid: u32) {
    let _ = Command::new("taskkill").args(["/T", "/F", "/PID", &pid.to_string()]).creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
}

/// Ask the worker `pid` to stop, as Ctrl+C in its console would: through a helper (this exe with [`CTRL_C_FLAG`]),
/// since attaching to another console would take this process's Ctrl+C handling with it. False if it couldn't start.
fn ask_stop(helper: Option<&Path>, pid: u32) -> bool {
    let Some(me) = helper.map(Path::to_path_buf).or_else(|| std::env::current_exe().ok()) else { return false };
    Command::new(me).arg(CTRL_C_FLAG).arg(pid.to_string()).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        .spawn().is_ok()
}

/// The helper's whole work: attach to process `pid`'s console and send Ctrl+C to everything in it (the worker and the
/// interpreter it may have started), ignoring it here. Exit code 0 when it was sent.
pub fn send_ctrl_c(pid: Option<&String>) -> i32 {
    use windows::Win32::System::Console::{AttachConsole, FreeConsole, GenerateConsoleCtrlEvent, SetConsoleCtrlHandler, CTRL_C_EVENT};
    let Some(pid) = pid.and_then(|p| p.parse::<u32>().ok()) else { return 2 };
    unsafe {
        let _ = FreeConsole();
        if AttachConsole(pid).is_err() {
            return 1;
        }
        let _ = SetConsoleCtrlHandler(None, true);
        let sent = GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0).is_ok();
        // the event reaches the other processes on threads of their own: give it a moment before letting go of the console
        std::thread::sleep(Duration::from_millis(300));
        let _ = FreeConsole();
        if sent { 0 } else { 1 }
    }
}

/// Bring the game window of client `pid` to the front (the bots pause while the game isn't the active window).
pub fn focus_client(pid: u32) -> bool {
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::core::BOOL;
    use windows::Win32::UI::WindowsAndMessaging::*;
    struct Find {
        pid: u32,
        found: Option<HWND>,
    }
    unsafe extern "system" fn each(hwnd: HWND, lp: LPARAM) -> BOOL {
        let f = unsafe { &mut *(lp.0 as *mut Find) };
        let mut owner = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner)) };
        let top = unsafe { GetWindow(hwnd, GW_OWNER) }.map(|o| o.is_invalid()).unwrap_or(true);
        if owner == f.pid && top && unsafe { IsWindowVisible(hwnd) }.as_bool() && unsafe { GetWindowTextLengthW(hwnd) } > 0 {
            f.found = Some(hwnd);
            return BOOL(0);
        }
        BOOL(1)
    }
    let mut f = Find { pid, found: None };
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut f as *mut Find as isize));
        let Some(hwnd) = f.found else { return false };
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        SetForegroundWindow(hwnd).as_bool()
    }
}

impl Bots {
    /// What the page needs to show: the program, the bots, and why something is missing.
    pub fn info(&self, picked: Option<&str>) -> Value {
        let found = program_for(picked);
        let program = found.as_ref().map(|(p, _)| p);
        let catalog = load_catalog();
        let problem = match (program, &catalog) {
            (None, _) if picked.is_some_and(|p| !p.trim().is_empty()) => Some("IMAGINATION isn't where it was picked any more. Pick IMAGINATION.exe again.".to_string()),
            (None, _) => Some("BABEL didn't find IMAGINATION. Start it, then press Look again, or pick IMAGINATION.exe (in the folder you extracted IMAGINATION.zip into).".to_string()),
            (Some(p), _) if in_zip(p) => Some("IMAGINATION is running from inside its zip, from a Temp folder Windows removes. Extract IMAGINATION.zip (right-click it, Extract All), start IMAGINATION.exe from there, then press Look again.".to_string()),
            (_, Err(e)) => Some(e.clone()),
            _ => None,
        };
        json!({
            "program": found.as_ref().map(|(p, how)| json!({ "path": p.path.to_string_lossy(), "kind": p.kind, "picked": *how == "picked", "found": how })),
            "bots": catalog.as_ref().ok().map(|c| Value::Object(c.bots.clone())),
            // WebView2 hands the page every object with its keys sorted: the catalog's own order travels as lists
            "order": catalog.as_ref().ok().map(|c| c.bots.keys().cloned().collect::<Vec<_>>()),
            "optionOrder": catalog.as_ref().ok().map(|c| c.bots.iter()
                .map(|(id, b)| (id.clone(), json!(b.get("options").and_then(Value::as_object).map(|o| o.keys().cloned().collect::<Vec<_>>()).unwrap_or_default())))
                .collect::<Map<String, Value>>()),
            "problem": problem,
        })
    }

    /// Start `bot` on client `client` with the page's option values. The game window is brought to the front.
    pub fn start(&self, picked: Option<&str>, bot: &str, client: u32, given: &Value, extra: &Value) -> Result<Value> {
        let program = program_for(picked).map(|(p, _)| p)
        .ok_or_else(|| user_error("BABEL didn't find IMAGINATION. Pick IMAGINATION.exe first."))?;
        let catalog = load_catalog().map_err(user_error)?;
        let spec = catalog.bots.get(bot).ok_or_else(|| user_error(format!("IMAGINATION has no bot called {bot}.")))?;
        let options = build_options(spec, given, extra)?;
        if !crate::backend::client_pids().contains(&client) {
            return Err(user_error("That game window isn't open any more. Pick another one."));
        }
        let seq = self.spawn(&program, &catalog.bundle, bot, client, options)?;
        let focused = focus_client(client);
        Ok(json!({ "seq": seq, "focused": focused }))
    }

    /// Start the worker for `bot` on client `client` with these (checked) options; the run's number.
    fn spawn(&self, program: &Program, bundle: &Path, bot: &str, client: u32, options: Map<String, Value>) -> Result<u64> {
        let mut slot = lock(&self.run);
        if slot.as_ref().is_some_and(|r| r.ended.is_none()) {
            return Err(user_error("A bot is already running. Stop it first."));
        }
        let mut cmd = Command::new(&program.exe);
        cmd.args(&program.args)
            .arg("--worker")
            .arg(bundle)
            .arg(bot)
            .arg(client.to_string())
            .arg(Value::Object(options).to_string())
            .current_dir(&program.dir)
            .env("PYTHONIOENCODING", "utf-8")
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // A process started with Ctrl+C turned off passes that on to the processes it starts (a console parent such as
        // cargo can turn it off), and the worker could then never be stopped cleanly: turn it on before starting it.
        // BABEL has no console of its own, so no Ctrl+C ever reaches it.
        unsafe {
            let _ = windows::Win32::System::Console::SetConsoleCtrlHandler(None, false);
        }
        let mut child = cmd.spawn().map_err(|e| user_error(format!("IMAGINATION couldn't be started: {e}")))?;
        let out = Arc::new(Mutex::new(Output { open: 2, ..Default::default() }));
        if let Some(s) = child.stdout.take() {
            read_stream(s, out.clone());
        } else {
            lock(&out).open -= 1;
        }
        if let Some(s) = child.stderr.take() {
            read_stream(s, out.clone());
        } else {
            lock(&out).open -= 1;
        }
        let seq = {
            let mut s = lock(&self.seq);
            *s += 1;
            *s
        };
        imagine::log_info!("bot run {seq} started ({})", program.kind);
        *slot = Some(Run { seq, bot: bot.to_string(), client, child, out, started: Instant::now(), stop_asked: None, killed: false, ended: None, exited_at: None });
        Ok(seq)
    }

    /// The run's state and its output from line `from` on: { seq, bot, client, running, stopping, ended, error, lines,
    /// next, seconds }, or { seq: 0 } when nothing has run.
    pub fn poll(&self, from: usize) -> Value {
        let mut slot = lock(&self.run);
        let Some(r) = slot.as_mut() else { return json!({ "seq": 0 }) };
        if r.ended.is_none() {
            let code = match r.child.try_wait() {
                Ok(Some(st)) => Some(st.code()),
                _ => None,
            };
            if let Some(code) = code {
                let at = *r.exited_at.get_or_insert_with(Instant::now);
                // wait for the last lines (a moment at most: a child process could keep the pipe open)
                if lock(&r.out).open == 0 || at.elapsed() > Duration::from_secs(3) {
                    let name = if r.killed { "aborted" } else { exit_name(code) };
                    r.ended = Some(name);
                    imagine::log_info!("bot run {} ended: {name} ({} s)", r.seq, r.started.elapsed().as_secs());
                }
            } else if r.stop_asked.is_some_and(|t| t.elapsed() > Duration::from_secs(STOP_SECONDS)) && !r.killed {
                kill_tree(r.child.id());
                r.killed = true;
                lock(&r.out).push(json!({ "kind": "babel", "level": 30, "text": format!("The bot didn't stop within {STOP_SECONDS} seconds of Stop, so BABEL ended it.") }));
            }
        }
        let o = lock(&r.out);
        let start = from.saturating_sub(o.dropped).min(o.lines.len());
        json!({
            "seq": r.seq, "bot": r.bot, "client": r.client,
            "running": r.ended.is_none(), "stopping": r.stop_asked.is_some() && r.ended.is_none(),
            "ended": r.ended, "error": o.error,
            "lines": &o.lines[start..], "next": o.dropped + o.lines.len(),
            "seconds": r.started.elapsed().as_secs(),
        })
    }

    /// Ask the running bot to stop (Ctrl+C); [`poll`](Self::poll) ends it if it hasn't 10 seconds later.
    pub fn stop(&self) -> Value {
        let mut slot = lock(&self.run);
        let Some(r) = slot.as_mut().filter(|r| r.ended.is_none()) else { return json!({ "stopping": false }) };
        if r.stop_asked.is_none() {
            r.stop_asked = Some(Instant::now());
            if !ask_stop(self.helper.as_deref(), r.child.id()) {
                kill_tree(r.child.id());
                r.killed = true;
            }
        }
        json!({ "stopping": true })
    }

    /// BABEL is closing: stop a running bot (Ctrl+C, then ended if it is still there a few seconds later).
    pub fn shutdown(&self) {
        let mut slot = lock(&self.run);
        let Some(r) = slot.as_mut().filter(|r| r.ended.is_none()) else { return };
        if matches!(r.child.try_wait(), Ok(Some(_))) {
            return;
        }
        if r.stop_asked.is_none() {
            ask_stop(self.helper.as_deref(), r.child.id());
        }
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until {
            if matches!(r.child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        kill_tree(r.child.id());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> Value {
        json!({ "help": "", "options": {
            "ranks": { "type": "str", "help": "" },
            "mitama": { "type": "int", "default": null, "min": 1, "max": 4 },
            "check": { "type": "bool", "default": false } } })
    }

    #[test]
    fn options_are_filled_like_imagination() {
        let o = build_options(&spec(), &json!({ "ranks": " 8 ", "check": true }), &Value::Null).unwrap();
        assert_eq!(Value::Object(o), json!({ "ranks": "8", "mitama": null, "check": true }));
    }

    #[test]
    fn required_and_range_are_checked() {
        assert!(build_options(&spec(), &json!({}), &Value::Null).is_err());
        assert!(build_options(&spec(), &json!({ "ranks": "8", "mitama": 5 }), &Value::Null).is_err());
        assert!(build_options(&spec(), &json!({ "ranks": "8", "mitama": "x" }), &Value::Null).is_err());
        let o = build_options(&spec(), &json!({ "ranks": "8", "mitama": "3" }), &Value::Null).unwrap();
        assert_eq!(o["mitama"], json!(3));
    }

    #[test]
    fn extra_words_only_for_bots_that_take_them() {
        let mut s = spec();
        let words = json!(["--luck", "0"]);
        assert!(build_options(&s, &json!({ "ranks": "8" }), &words).unwrap().get("extra").is_none());
        s["extra"] = json!(true);
        assert_eq!(build_options(&s, &json!({ "ranks": "8" }), &words).unwrap()["extra"], words);
    }

    /// A pretend bundle: prints and logs a line every 0.3 s (never touches a game).
    const FAKE_BUNDLE: &str = "import logging, time\nAPI_VERSION = 1\nlog = logging.getLogger('bot')\n\ndef run(bot, options, pid):\n    if bot == 'fail':\n        log.error('cannot go on: %s', 'reason')\n        return 1\n    i = 0\n    while options.get('forever') or i < options['n']:\n        print(f'line {i} pid {pid}')\n        log.info('step %d', i)\n        i += 1\n        time.sleep(0.3)\n    return 0\n";

    fn wait_end(bots: &Bots, secs: u64) -> Value {
        let until = Instant::now() + Duration::from_secs(secs);
        loop {
            let p = bots.poll(0);
            if !p["running"].as_bool().unwrap_or(false) || Instant::now() > until {
                return p;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// The real worker of an IMAGINATION source checkout (found as BABEL finds it, or IMAGINATION_DIR) with a pretend
    /// bundle, and BABEL.exe (built first: cargo build --release) as the Ctrl+C helper:
    /// cargo test --release -p imagine-tracker -- --ignored a_run
    #[test]
    #[ignore]
    fn a_run_is_followed_and_stopped_with_ctrl_c() {
        let program = std::env::var_os("IMAGINATION_DIR").and_then(|d| program_at(Path::new(&d))).or_else(|| find_program().map(|(p, _)| p)).expect("IMAGINATION");
        let helper = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..").join("target").join("release").join("BABEL.exe");
        assert!(helper.is_file(), "build BABEL.exe first");
        let dir = std::env::temp_dir().join(format!("babel-bots-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bundle = dir.join("bundle.py");
        std::fs::write(&bundle, FAKE_BUNDLE).unwrap();
        let bots = Bots { helper: Some(helper), ..Default::default() };
        let opts = |v: Value| v.as_object().unwrap().clone();

        // finishes by itself: every printed and logged line arrives, in order
        bots.spawn(&program, &bundle, "count", 4242, opts(json!({ "n": 3 }))).unwrap();
        let p = wait_end(&bots, 30);
        assert_eq!(p["ended"], json!("finished"), "{p}");
        let texts: Vec<&str> = p["lines"].as_array().unwrap().iter().filter_map(|l| l["text"].as_str()).collect();
        assert_eq!(texts, ["line 0 pid 4242", "step 0", "line 1 pid 4242", "step 1", "line 2 pid 4242", "step 2"], "{p}");

        // stops for a reason it logged
        bots.spawn(&program, &bundle, "fail", 4242, opts(json!({}))).unwrap();
        let p = wait_end(&bots, 30);
        assert_eq!(p["ended"], json!("stopped"), "{p}");
        assert_eq!(p["error"], json!("cannot go on: reason"), "{p}");

        // Stop: Ctrl+C through the helper, well before BABEL would end it
        bots.spawn(&program, &bundle, "count", 4242, opts(json!({ "forever": true }))).unwrap();
        assert!(bots.spawn(&program, &bundle, "count", 4242, opts(json!({ "n": 1 }))).is_err(), "one bot at a time");
        let until = Instant::now() + Duration::from_secs(30);
        while bots.poll(0)["lines"].as_array().map_or(0, Vec::len) < 4 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(200));
        }
        let asked = Instant::now();
        bots.stop();
        let p = wait_end(&bots, 20);
        assert_eq!(p["ended"], json!("aborted"), "{p}");
        assert!(asked.elapsed() < Duration::from_secs(STOP_SECONDS), "it took {:?}: ended, not stopped by Ctrl+C", asked.elapsed());
        assert!(!p["lines"].as_array().unwrap().iter().any(|l| l["kind"] == json!("babel")), "{p}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The installed IMAGINATION's catalog and bundle (this PC's): cargo test --release -p imagine-tracker -- --ignored installed
    #[test]
    #[ignore]
    fn installed_catalog_is_read() {
        let c = load_catalog().expect("IMAGINATION installed");
        assert!(c.bundle.is_file());
        // in the catalog's own order (the page shows them so)
        assert_eq!(c.bots.keys().next().map(String::as_str), Some("rebirth"), "{:?}", c.bots.keys().collect::<Vec<_>>());
        // every option of every bot can be filled from nothing but its defaults, except the ones IMAGINATION needs
        for (name, spec) in &c.bots {
            let needed: Vec<&String> = spec["options"].as_object().unwrap().iter().filter(|(_, o)| o.get("default").is_none() && o["type"] != json!("bool")).map(|(n, _)| n).collect();
            let given: Map<String, Value> = needed.iter().map(|n| ((*n).clone(), json!("1"))).collect();
            build_options(spec, &Value::Object(given), &json!([])).unwrap_or_else(|e| panic!("{name}: {e}"));
        }
    }

    #[test]
    fn worker_lines_are_read() {
        assert_eq!(parse_line(r#"{"kind":"print","text":"hi"}"#), json!({ "kind": "print", "text": "hi" }));
        let l = parse_line(r#"{"kind":"log","name":"x","level":40,"created":1.0,"message":"bad","exc":"Traceback\nValueError: x\n"}"#);
        assert_eq!(l["level"], json!(40));
        assert_eq!(l["text"], json!("bad\nTraceback\nValueError: x"));
        assert_eq!(parse_line("Fatal Python error"), json!({ "kind": "raw", "level": 40, "text": "Fatal Python error" }));
        assert!(parse_line(r#"{"kind":"names","names":{}}"#).is_null());
    }
}
