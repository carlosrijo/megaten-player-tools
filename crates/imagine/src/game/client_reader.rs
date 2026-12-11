//! Port of `src/Game/ClientReader.cs`: where the IMAGINE client (32-bit ImagineClient) keeps things. All addresses are
//! heap addresses that change every session, so each structure is found by a signature, never a fixed address.
//!
//! The record types (Nameplate, GearGrid, WornItem, SetRecord, InfoWindow) are in `game::types`; `UserError` is in
//! `crate::error`.
//!
//! Notes on the port:
//!   * C# `FindClient` returned a `System.Diagnostics.Process`; here it is a [`ClientProcess`] (pid, exe path, folder,
//!     start time, and [`ClientProcess::main_window_handle`]).
//!   * C# `GearGrid.Tarot/Soul == null` ("the enchant ids could not be read, only the items are known") is an EMPTY
//!     `Vec` in `game::types::GearGrid` (a real grid always has 15 entries).

// The checks keep the C# shape (`x < 1 || x > 99`, index loops, nested ifs) so each line can be compared with the original.
#![allow(clippy::manual_range_contains, clippy::needless_range_loop, clippy::collapsible_if)]

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime};
use indexmap::{IndexMap, IndexSet};

use super::types::{GearGrid, InfoWindow, Nameplate, SetRecord, WornItem};
use crate::memory::{GameMemory, find_bytes, find_i32_in_range, find_u32, i16_at, i32_at, u16_at, u32_at};
use crate::text::{eq_ic, ic_key};
use crate::{Result, user_error};

pub const STAT_NAMES: [&str; 12] =
    ["STR", "MAG", "VIT", "INT", "SPD", "LUCK", "CLS-R", "LNG-R", "Spell", "Support", "P.Def", "M.Def"];
pub const SLOT_NAMES: [&str; 15] = [
    "Weapon", "Bullets", "Ring", "Earring", "Talisman", "Head", "Face", "Top", "Neck", "Back", "Arms", "COMP", "Bottom", "Feet", "Extra",
];

/// Shift-JIS (code page 932) text from the game's memory, decoded the way .NET's code page 932 does (checked against
/// it for every one- and two-byte sequence): bytes that are no character become U+30FB (a lead byte takes the byte
/// after it along, a lone lead at the end stands alone) or, for 0xA0 and 0xFD-0xFF, U+F8F0-U+F8F3; `encoding_rs`
/// would give U+FFFD there. Everything valid is decoded by `encoding_rs`.
pub fn sjis(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            0x00..=0x80 => {
                out.push(b as char);
                i += 1;
            }
            0xA1..=0xDF => {
                out.push(char::from_u32(0xFF61 + (b - 0xA1) as u32).unwrap_or('\u{FFFD}'));
                i += 1;
            }
            0xA0 => {
                out.push('\u{F8F0}');
                i += 1;
            }
            0xFD..=0xFF => {
                out.push(char::from_u32(0xF8F1 + (b - 0xFD) as u32).unwrap_or('\u{FFFD}'));
                i += 1;
            }
            _ => {
                // a lead byte (0x81-0x9F, 0xE0-0xFC)
                if i + 1 < bytes.len() {
                    match encoding_rs::SHIFT_JIS.decode_without_bom_handling_and_without_replacement(&bytes[i..i + 2]) {
                        Some(s) => out.push_str(&s),
                        None => out.push('\u{30FB}'),
                    }
                    i += 2;
                } else {
                    out.push('\u{30FB}');
                    i += 1;
                }
            }
        }
    }
    out
}


/// The longest character name taken from the game, in bytes (the status object holds 64 bytes; names in game are far
/// shorter, and 2-byte characters count double).
const NAME_MAX_BYTES: usize = 32;

/// A character name as the client stores it in a status object: up to 64 bytes, NUL-terminated. Returns the name and
/// its length in bytes, or None when the bytes can't be a name.
///
/// Every printable ASCII character is allowed, the space included (2026-11-24: a player named "Chidori Y." was never
/// found because the check took only 0x21-0x7E; the client holds demon names like "Frost Ace" with their spaces, so the
/// space is stored as is). Bytes of 0x80 and above are read as Shift-JIS (code page 932, the encoding of every other
/// text in the client) and only taken when the whole name decodes without a bad sequence. That part is NOT checked in
/// game: no character with such a name was open. The name is kept as is, trailing space included (the game shows it).
/// A name of only spaces, or one with a control character, is not a name.
pub fn parse_name(raw: &[u8]) -> Option<(String, usize)> {
    let len = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    let bytes = &raw[..len];
    if len == 0 || len > NAME_MAX_BYTES || bytes.iter().all(|&b| b == b' ') || bytes.iter().any(|&b| b < 0x20 || b == 0x7F) {
        return None;
    }
    if bytes.is_ascii() {
        return Some((String::from_utf8_lossy(bytes).into_owned(), len));
    }
    encoding_rs::SHIFT_JIS.decode_without_bom_handling_and_without_replacement(bytes).map(|s| (s.into_owned(), len))
}

/// A character name as it is searched for in the client's memory: ASCII as is, anything else in Shift-JIS (see
/// [`parse_name`]); a character Shift-JIS has no code for becomes '?', as C# `Encoding.ASCII.GetBytes` did for all of them.
fn name_bytes(s: &str) -> Vec<u8> {
    if s.is_ascii() {
        return s.as_bytes().to_vec();
    }
    let mut out = Vec::with_capacity(s.len() * 2);
    for c in s.chars() {
        let mut one = [0u8; 4];
        let (bytes, _, unmappable) = encoding_rs::SHIFT_JIS.encode(c.encode_utf8(&mut one));
        if unmappable {
            out.push(b'?');
        } else {
            out.extend_from_slice(&bytes);
        }
    }
    out
}

/// C# `DateTime.MinValue`.
pub fn min_date_time() -> NaiveDateTime {
    NaiveDate::from_ymd_opt(1, 1, 1).unwrap().and_hms_opt(0, 0, 0).unwrap()
}

// ---------- Running clients (the C# `Process` objects) ----------

/// What the callers used of a C# `System.Diagnostics.Process` for an ImagineClient: its id, exe, start time and
/// main window.
#[derive(Debug, Clone)]
pub struct ClientProcess {
    pub pid: u32,
    /// full path of ImagineClient.exe (None when it can't be read)
    pub exe_path: Option<PathBuf>,
    /// the install folder's name: the last part of the exe's directory ("" when unknown)
    pub folder: String,
    /// local start time ([`min_date_time`] when unknown)
    pub started: NaiveDateTime,
}

impl ClientProcess {
    /// C# `Process.Id`.
    pub fn id(&self) -> u32 {
        self.pid
    }

    /// C# `Process.MainWindowHandle`: the first visible, unowned top-level window of the process, 0 when it has none.
    pub fn main_window_handle(&self) -> isize {
        main_window_of(self.pid)
    }
}

mod sys {
    use super::*;
    use windows::Win32::Foundation::{CloseHandle, FILETIME, HWND, LPARAM};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GW_OWNER, GetWindow, GetWindowThreadProcessId, IsWindowVisible};
    use windows::core::{BOOL, PWSTR};

    /// Pids of every running process called `name` (case-insensitive, with or without ".exe"), in system order.
    pub fn pids_named(name: &str) -> Vec<u32> {
        let mut res = Vec::new();
        // SAFETY: Toolhelp snapshot walk with a correctly sized entry; the handle is closed at the end.
        unsafe {
            let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return res };
            let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut ok = Process32FirstW(snap, &mut e).is_ok();
            while ok {
                let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
                let exe = String::from_utf16_lossy(&e.szExeFile[..len]);
                let stem = if exe.len() > 4 && exe[exe.len() - 4..].eq_ignore_ascii_case(".exe") { &exe[..exe.len() - 4] } else { &exe[..] };
                if stem.eq_ignore_ascii_case(name) {
                    res.push(e.th32ProcessID);
                }
                ok = Process32NextW(snap, &mut e).is_ok();
            }
            let _ = CloseHandle(snap);
        }
        res
    }

    /// (exe path, start time) of a process, each None when it can't be read. Opened with the limited query right
    /// (a subset of PROCESS_QUERY_INFORMATION): nothing of the process's memory is reachable through it.
    pub fn exe_and_start(pid: u32) -> (Option<PathBuf>, Option<NaiveDateTime>) {
        // SAFETY: plain Win32 calls with correctly sized buffers; the handle is closed.
        unsafe {
            let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return (None, None) };
            let mut buf = vec![0u16; 32768];
            let mut n = buf.len() as u32;
            let exe = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut n)
                .ok()
                .map(|_| PathBuf::from(String::from_utf16_lossy(&buf[..n as usize])));
            let (mut c, mut x, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
            let start = GetProcessTimes(h, &mut c, &mut x, &mut k, &mut u).ok().and_then(|_| filetime_local(&c));
            let _ = CloseHandle(h);
            (exe, start)
        }
    }

    fn filetime_local(ft: &FILETIME) -> Option<NaiveDateTime> {
        let t = ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64;
        let secs = (t / 10_000_000) as i64 - 11_644_473_600;
        let nanos = ((t % 10_000_000) * 100) as u32;
        let utc = DateTime::from_timestamp(secs, nanos)?;
        Some(utc.with_timezone(&Local).naive_local())
    }

    struct Finder {
        pid: u32,
        found: isize,
    }

    unsafe extern "system" fn each_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: lparam is the address of the Finder `main_window_of` keeps alive for the whole EnumWindows call.
        let f = unsafe { &mut *(lparam.0 as *mut Finder) };
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid == f.pid && unsafe { IsWindowVisible(hwnd) }.as_bool() {
            let owned = unsafe { GetWindow(hwnd, GW_OWNER) }.map(|o| !o.0.is_null()).unwrap_or(false);
            if !owned {
                f.found = hwnd.0 as isize;
                return BOOL(0);
            }
        }
        BOOL(1)
    }

    pub fn main_window_of(pid: u32) -> isize {
        let mut f = Finder { pid, found: 0 };
        // SAFETY: the callback only touches `f`, which outlives the call.
        unsafe {
            let _ = EnumWindows(Some(each_window), LPARAM(&mut f as *mut Finder as *mut c_void as isize));
        }
        f.found
    }
}

use sys::main_window_of;

/// The exe of any running process by id (C# `Process.GetProcessById(pid).MainModule.FileName`); None when it can't be read.
pub fn process_exe_path(pid: u32) -> Option<PathBuf> {
    sys::exe_and_start(pid).0
}

/// Every running ImagineClient as the callers see it (C# `Process.GetProcessesByName("ImagineClient")`).
pub fn client_processes() -> Vec<ClientProcess> {
    sys::pids_named("ImagineClient")
        .into_iter()
        .map(|pid| {
            let (exe, start) = sys::exe_and_start(pid);
            // C#: Path.GetFileName(Path.GetDirectoryName(p.MainModule.FileName)) ?? ""
            let folder = exe
                .as_ref()
                .and_then(|e| e.parent())
                .and_then(|d| d.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            ClientProcess { pid, exe_path: exe, folder, started: start.unwrap_or_else(min_date_time) }
        })
        .collect()
}

// ---------- Who is logged in ----------

/// The running client whose OWN character is `name` (several clients may be open).
/// Just finding the name is not enough: a client also holds status records of other players it can see, so with
/// two characters near each other each client contains both names. (That picked Rubito's client for "Rokujuu".)
/// The owner is decided by [`detect_character`]; the answer per client is remembered for a minute, since a snapshot
/// asks more than once.
pub fn find_client(name: &str) -> Result<ClientProcess> {
    let procs = client_processes();
    if procs.is_empty() {
        return Err(user_error("ImagineClient is not running."));
    }
    for p in procs {
        if owner_of(&p).is_some_and(|n| eq_ic(&n, name)) {
            return Ok(p);
        }
        // Inside share_sweeps, looking at another client kept a copy of its memory (~1-2 GB) that nothing else in
        // this scope will use: let it go now rather than at the end of the scope.
        crate::memory::release_sweep(p.pid);
    }
    Err(user_error(format!("No running client has '{name}' logged in.")))
}

type OwnerKey = (u32, NaiveDateTime);
/// (name, level, when looked up)
type OwnerAnswer = (Option<String>, i32, Instant);
static OWNERS: Mutex<Option<IndexMap<OwnerKey, OwnerAnswer>>> = Mutex::new(None);

fn with_owners<T>(f: impl FnOnce(&mut IndexMap<OwnerKey, OwnerAnswer>) -> T) -> T {
    let mut g = OWNERS.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(IndexMap::new))
}

/// Who is logged in to this client (None = nobody), looked up at most once a minute per client.
fn owner_of(p: &ClientProcess) -> Option<String> {
    owner(p).0
}

fn owner(p: &ClientProcess) -> (Option<String>, i32) {
    let key = (p.pid, p.started);
    let known = with_owners(|o| match o.get(&key) {
        Some((Some(n), lvl, at)) if at.elapsed() < Duration::from_secs(60) => Some((Some(n.clone()), *lvl)),
        _ => None,
    });
    if let Some(k) = known {
        return k;
    }
    let who = GameMemory::new(p.pid).ok().and_then(|mem| detect_character(&mem));
    let (name, level) = match who {
        Some((n, l)) => (Some(n), l),
        None => (None, 0),
    };
    with_owners(|o| {
        o.insert(key, (name.clone(), level, Instant::now()));
    });
    (name, level)
}

// ---------- Who is logged in: found without knowing the name ----------
/// The logged-in character's name and level. First from the own character record (the path [`read_own_status`]
/// uses): character record (vtable 0x16CB8F4) with the own flag 0x100 at +8 -> +12 status object (vtable 0x16CB904):
/// +8 name (ASCII, NUL-terminated), +132 level (byte). Other players, NPCs and demons have records of the same class
/// without the flag. Seen 2026-11-24: exactly one own record per client (Accsquad5 96, Nobitta 93), ~0.4 s each.
/// That client (Accsquad5, just logged in, full HP/MP) had no nameplate record at all, so the older nameplate count
/// below said "nobody logged in"; it stays as the fallback when no own record (or more than one name) is found.
pub fn detect_character(mem: &GameMemory) -> Option<(String, i32)> {
    detect_by_own_record(mem).or_else(|| detect_by_nameplate(mem))
}

fn detect_by_own_record(mem: &GameMemory) -> Option<(String, i32)> {
    let mut res: Option<(String, i32)> = None;
    for (r, buf) in mem.scan() {
        if r.base < 0x02000000 {
            continue;
        }
        let buf: &[u8] = &buf;
        let mut p = 0usize;
        while let Some(pp) = find_u32(buf, CHARACTER_VTABLE, p) {
            p = pp + 4;
            if pp + 16 > buf.len() {
                break;
            }
            if (u32_at(buf, pp + 8) & 0x100) == 0 {
                continue;
            }
            let st = u32_at(buf, pp + 12);
            let Some(s) = (if st > 0x10000 { mem.read(st as i64, 136) } else { None }) else { continue };
            let Some((name, lvl)) = own_name_and_level(&s) else { continue };
            match &res {
                Some((n, _)) if *n != name => return None,
                _ => res = Some((name, lvl)),
            }
        }
    }
    res
}

/// The name and level in a status object (its first 136 bytes) of an own-character record, None when it is not one.
fn own_name_and_level(s: &[u8]) -> Option<(String, i32)> {
    if s.len() < 136 || u32_at(s, 0) != STATUS_VTABLE {
        return None;
    }
    let (name, _) = parse_name(&s[8..72])?;
    let lvl = s[132] as i32;
    (1..=99).contains(&lvl).then_some((name, lvl))
}

// The fallback. The client keeps many copies of status records shaped like the nameplate below: name (ASCII, zero-padded to 64
// bytes) at H-68, level int32 at H-4, then HP, MaxHP, MP, MaxMP. Seen 2026-11-22 in two clients at once:
//   own character   : int32 at name-8 = 0xEEA6, int32 at name-4 = 1   (Rubito x566, Rokujuu x86)
//   partner demon   : int32 at name-8 = 0x4291, int32 at name-4 = 0   (Alilat x70)
// Other players and NPCs did not have zero-padded records of this shape. So: the own character is the name with
// the most records marked 1; if no record is marked (a different client build), the most frequent name overall.
// Names are read by [`parse_name`] (spaces and punctuation allowed).
fn detect_by_nameplate(mem: &GameMemory) -> Option<(String, i32)> {
    let mut marked: IndexMap<String, (i32, i32)> = IndexMap::new();
    let mut any: IndexMap<String, (i32, i32)> = IndexMap::new();
    for (_, buf) in mem.scan() {
        let buf: &[u8] = &buf;
        // the level int32 sits at H-4: the vectorised prefilter finds the words that are a level (1..=99)
        let mut at = 72usize;
        while let Some(q) = find_i32_in_range(buf, 1, 99, at) {
            at = q + 4;
            let h = q + 4;
            if h + 16 > buf.len() {
                break;
            }
            let lvl = i32_at(buf, h - 4);
            let cur = i32_at(buf, h);
            let max = i32_at(buf, h + 4);
            let mp = i32_at(buf, h + 8);
            let mmax = i32_at(buf, h + 12);
            if max < 1 || max > 30000 || cur < 0 || cur > max || mmax < 0 || mmax > 30000 || mp < 0 || mp > mmax {
                continue;
            }
            let n = h - 68;
            let Some((name, len)) = parse_name(&buf[n..h - 4]) else { continue };
            if buf[n + len..h - 4].iter().any(|&b| b != 0) {
                continue;
            }
            let into = if i32_at(buf, n - 4) == 1 { &mut marked } else { &mut any };
            let seen = into.get(&name).copied().unwrap_or((0, 0));
            into.insert(name, (seen.0 + 1, seen.1.max(lvl)));
        }
    }
    let pool = if !marked.is_empty() { marked } else { any };
    // OrderByDescending(count) is stable: the first name wins a tie
    let mut best: Option<(&String, &(i32, i32))> = None;
    for kv in pool.iter().filter(|(_, v)| v.0 >= 3) {
        if best.is_none_or(|b| kv.1.0 > b.1.0) {
            best = Some(kv);
        }
    }
    best.map(|(k, v)| (k.clone(), v.1))
}

/// One running game client: which install folder it runs from and who is logged in (None = nobody yet).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientInfo {
    pub pid: u32,
    pub folder: String,
    pub started: NaiveDateTime,
    pub character: Option<String>,
    pub level: i32,
}

/// Every running client with its logged-in character. Takes about a second per client.
pub fn list_clients() -> Vec<ClientInfo> {
    list_clients_with(false)
}

/// [`list_clients`]; with `keep_known`, a client whose character was already found keeps that answer (however old)
/// and only the others are looked at again. For the page's background check while a client sits at the title
/// screen: it re-read every client, ~1 s of memory reading each, every half minute.
pub fn list_clients_with(keep_known: bool) -> Vec<ClientInfo> {
    let mut res = Vec::new();
    for p in client_processes() {
        let key = (p.pid, p.started);
        let known = if keep_known { with_owners(|o| o.get(&key).and_then(|(n, lvl, _)| n.clone().map(|n| (Some(n), *lvl)))) } else { None };
        let who = match known {
            Some(k) => k,
            None => {
                // A fresh look (logins change); it also refreshes what find_client remembers.
                with_owners(|o| {
                    o.shift_remove(&key);
                });
                owner(&p)
            }
        };
        res.push(ClientInfo { pid: p.pid, folder: p.folder.clone(), started: p.started, character: who.0, level: who.1 });
    }
    res.sort_by(|a, b| ic_key(&a.folder).cmp(&ic_key(&b.folder)).then(a.pid.cmp(&b.pid)));
    res
}

// ---------- Nameplate: always present while logged in ----------
// name (ASCII, NUL-terminated) at H-68, level int32 at H-4, then HP, MaxHP, MP, MaxMP int32 at H+0..H+12.
// HP/MP are NOT reliable (dozens of history copies); use it for the level.
pub fn read_nameplate(mem: &GameMemory, name: &str) -> Option<Nameplate> {
    let mut pat = name_bytes(name);
    pat.push(0);
    for (_, buf) in mem.scan() {
        let buf: &[u8] = &buf;
        let mut p = 0usize;
        while p + pat.len() <= buf.len() {
            let Some(k) = find_bytes(&buf[p..], &pat) else { break };
            let i = p + k;
            p = i + 1;
            let hp = i + 68;
            if hp + 16 > buf.len() || hp < 4 {
                continue;
            }
            let lvl = i32_at(buf, hp - 4);
            let cur = i32_at(buf, hp);
            let max = i32_at(buf, hp + 4);
            let mp = i32_at(buf, hp + 8);
            let mmax = i32_at(buf, hp + 12);
            if lvl < 1 || lvl > 99 || max < 1 || max > 30000 || cur < 0 || cur > max || mmax < 0 || mmax > 30000 || mp < 0 || mp > mmax {
                continue;
            }
            return Some(Nameplate { level: lvl, hp: cur, max_hp: max, mp, max_mp: mmax });
        }
    }
    None
}

// ---------- Information window ----------
// S = address of name + 76. Level int16 at S-40; HP, MaxHP, MP, MaxMP int32 at S-36..S-24;
// 12 stats as int32 (base, bonus) pairs at S+0..S+92 (StatNames order);
// 15 gear records of 2072 bytes from S+316: [itemId][int][0][itemId] then the tooltip text (Shift-JIS, NUL-terminated) at +16.
const REC_SIZE: usize = 2072;

pub fn read_info_window(mem: &GameMemory, name: &str, is_known_item: impl Fn(i32) -> bool) -> Option<InfoWindow> {
    let mut pat = name_bytes(name);
    pat.push(0);
    for name_at in mem.find_bytes(&pat, 2000) {
        let s = name_at + 76;
        let Some(b) = mem.read(s - 80, 80 + 96) else { continue };
        let lvl = i16_at(&b, 40) as i32;
        let hp = i32_at(&b, 44);
        let mhp = i32_at(&b, 48);
        let mp = i32_at(&b, 52);
        let mmp = i32_at(&b, 56);
        if !(1..=99).contains(&lvl) {
            continue;
        }
        if mhp < 1 || mhp > 30000 || hp < 0 || hp > mhp {
            continue;
        }
        if mmp < 0 || mmp > 30000 || mp < 0 || mp > mmp {
            continue;
        }
        let mut pairs = vec![0i32; 24];
        let mut ok = true;
        for (i, pr) in pairs.iter_mut().enumerate() {
            *pr = i32_at(&b, 80 + i * 4);
            if *pr < -2000 || *pr > 10000 {
                ok = false;
            }
        }
        if !ok {
            continue;
        }
        let Some(gear) = mem.read(s + 316, 15 * REC_SIZE) else { continue };
        let items: Vec<i32> = (0..15).map(|k| i32_at(&gear, k * REC_SIZE)).collect();
        if items[0] > 0 && !is_known_item(items[0]) {
            continue;
        }
        let mut texts = Vec::with_capacity(15);
        for k in 0..15 {
            if items[k] <= 0 {
                texts.push(String::new());
                continue;
            }
            let o = k * REC_SIZE + 16;
            let mut len = 0usize;
            while len < REC_SIZE - 16 && gear[o + len] != 0 {
                len += 1;
            }
            texts.push(sjis(&gear[o..o + len]));
        }
        return Some(InfoWindow { address: s, level: lvl, hp, max_hp: mhp, mp, max_mp: mmp, pairs, items, texts });
    }
    None
}

// ---------- Equipped gear grid: always present ----------
// 15 records of 56 bytes in slot order, 5 per row, rows 560 bytes apart.
// Record: +0 itemId, +8 object id, +12 0, +16 0x01??0001 (middle byte is an item state flag), +20 -1.0f, +36 ms timestamp,
// +46 tarot enchant id (int16), +48 soul enchant id (int16); 32767 = no enchant. Ids match enchants.json / EnchantSetData.
// Old grids linger after a gear change; the live one is the complete grid written most recently.
fn gear_sig(b: &[u8], o: i64) -> bool {
    o >= 0 && (o as usize) + 24 <= b.len() && {
        let o = o as usize;
        i32_at(b, o + 12) == 0 && (u32_at(b, o + 16) & 0xFF00FFFF) == 0x01000001 && u32_at(b, o + 20) == 0xBF800000
    }
}

fn gear_off(k: usize) -> usize {
    (k / 5) * 560 + (k % 5) * 56
}

/// An enchant id as stored (32767 or <= 0 = none).
fn ench(v: i16) -> i32 {
    if v <= 0 || v == 32767 { 0 } else { v as i32 }
}

pub fn read_gear_grids(mem: &GameMemory) -> Vec<GearGrid> {
    let mut res = Vec::new();
    for (r, buf) in mem.scan() {
        let buf: &[u8] = &buf;
        let mut p = 0usize;
        while p + gear_off(14) + 24 <= buf.len() {
            let pp = p as i64;
            p += 4;
            if !gear_sig(buf, pp) || !gear_sig(buf, pp + 56) || gear_sig(buf, pp - 56) {
                continue;
            }
            let base = pp as usize;
            let mut matched = 0;
            let mut ids = vec![0i32; 15];
            let mut tarot = vec![0i32; 15];
            let mut soul = vec![0i32; 15];
            let mut newest: i64 = 0;
            for k in 0..15 {
                let o = base + gear_off(k);
                if !gear_sig(buf, o as i64) || o + 50 > buf.len() {
                    continue;
                }
                matched += 1;
                ids[k] = i32_at(buf, o);
                tarot[k] = ench(i16_at(buf, o + 46));
                soul[k] = ench(i16_at(buf, o + 48));
                let ts = u32_at(buf, o + 36) as i64;
                if ts > newest {
                    newest = ts;
                }
            }
            if matched < 12 {
                continue;
            }
            res.push(GearGrid { address: r.base + pp, ids, tarot, soul, matched, newest_ms: newest, details: None, details_missing: None, details_unread: Vec::new() });
            if res.len() >= 16 {
                return res;
            }
        }
    }
    res
}

/// What the logged-in character wears right now. The worn items come from the character's own equip map
/// ([`read_worn_items`]) and the tarot/soul enchant ids from each worn item's own record. The records are read slot by
/// slot: a worn slot whose record isn't found is listed in `details_unread` and left without details; the other slots
/// keep theirs (the gear grid that shows the same items then supplies the unread slots' enchant ids, when there is one).
/// If no record can be read at all, the gear grid that shows the same items supplies the enchant ids; when no grid
/// matches either (some clients have none at all), tarot and soul are EMPTY (C# null) and only the items are known.
/// If the equip map can't be found, falls back to the old rule: the complete grid written most recently.
pub fn live_gear(mem: &GameMemory) -> Option<GearGrid> {
    let equips = own_equipment_objects(mem);
    let worn = read_worn_items_in(mem, &equips);
    let mut why: Option<&'static str> = None;
    let mut grids_read: Option<Vec<GearGrid>> = None;
    if let Some(w) = &worn {
        match read_worn_details(mem, &equips, w) {
            Ok(found) => {
                let mut tarot: Vec<i32> = found.read.iter().map(|d| d.as_ref().map_or(0, |d| d.tarot)).collect();
                let mut soul: Vec<i32> = found.read.iter().map(|d| d.as_ref().map_or(0, |d| d.soul)).collect();
                if !found.unread.is_empty() {
                    // The worn slots without a record: a gear grid that shows the same items can still give their tarot
                    // and soul; without one those are not known (empty = unknown, as when no record could be read),
                    // and the slots with a record keep theirs in their details.
                    let grids = grids_read.insert(read_gear_grids(mem));
                    match newest_first(grids, &|g| g.ids == *w) {
                        Some(g) if g.tarot.len() == 15 && g.soul.len() == 15 => {
                            for &(k, _) in &found.unread {
                                tarot[k] = g.tarot[k];
                                soul[k] = g.soul[k];
                            }
                        }
                        _ => {
                            tarot = Vec::new();
                            soul = Vec::new();
                        }
                    }
                }
                return Some(GearGrid {
                    address: 0,
                    ids: w.clone(),
                    tarot,
                    soul,
                    matched: w.iter().filter(|&&i| i > 0).count() as i32,
                    newest_ms: 0,
                    details: Some(found.read),
                    details_missing: None,
                    details_unread: found.unread,
                });
            }
            Err(e) => why = Some(e),
        }
    }
    let grids = match grids_read {
        Some(g) => g,
        None => read_gear_grids(mem),
    };
    let g = match worn {
        None => newest_first(&grids, &|g| g.matched == 15),
        Some(w) => newest_first(&grids, &|g| g.ids == w).or_else(|| {
            Some(GearGrid {
                address: 0,
                ids: w.clone(),
                tarot: Vec::new(),
                soul: Vec::new(),
                matched: w.iter().filter(|&&i| i > 0).count() as i32,
                newest_ms: 0,
                details: None,
                details_missing: None,
                details_unread: Vec::new(),
            })
        }),
    };
    g.map(|g| GearGrid { details_missing: why.or(Some("worn-item map not found")), ..g })
}

/// OrderByDescending(NewestMs).FirstOrDefault(): the first of the newest grid that `pred` accepts.
fn newest_first(grids: &[GearGrid], pred: &dyn Fn(&GearGrid) -> bool) -> Option<GearGrid> {
    let mut best: Option<&GearGrid> = None;
    for g in grids.iter().filter(|g| pred(g)) {
        if best.is_none_or(|b| g.newest_ms > b.newest_ms) {
            best = Some(g);
        }
    }
    best.cloned()
}

// ---------- Worn items of the logged-in character: always present, empty slots included ----------
// Found 2026-11-22 (two clients, each seeing both characters). Class vtables are fixed addresses in this client
// build ("IMAGINE Version 1.670", image base 0x400000):
//   character record  [0x16CB8F4][1][flags][ptr][ptr2][-> equipment object][ptr3]...
//       the client's OWN character: flags 0x10F, ptr2 and ptr3 set.   Any other player: flags 5, ptr2 = ptr3 = 0.
//   equipment object  [0x16CB914][1][8 appearance bytes][2 words][map: worn items][x][map][x][map: looks]...
//       a map field is {head, size}; the worn-items map is at +24 (head) / +28 (size).
//   map nodes (old MSVC std::map): +0 left, +4 parent, +8 right, +12 key, +16 value, +21 "is head" byte;
//       head+4 is the root. Key = the game's equip type 0..14, value = item id. An empty slot has no node.
// Checked: Rubito's map equals his live gear grid; Rokujuu's (3 empty slots, no grid in that client) equals what
// the Information window showed.
const CHARACTER_VTABLE: u32 = 0x16CB8F4;
const EQUIPMENT_VTABLE: u32 = 0x16CB914;
/// game equip type -> this tool's slot order (SLOT_NAMES)
const SLOT_OF_EQUIP_TYPE: [usize; 15] = [5, 6, 8, 7, 10, 12, 13, 11, 2, 3, 14, 9, 4, 0, 1];

/// The game's equip type (0 Head ... 13 Weapon, 14 Bullets) of one of this tool's slots (-1 when not a slot).
pub fn equip_type_of_slot(slot: i32) -> i32 {
    SLOT_OF_EQUIP_TYPE.iter().position(|&s| s as i32 == slot).map_or(-1, |i| i as i32)
}

const STATUS_VTABLE: u32 = 0x16CB904;

/// The character's stats as the game holds them at all times (no window needed). C# `OwnStatus`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnStatus {
    pub level: i32,
    pub hp: i32,
    pub max_hp: i32,
    pub mp: i32,
    pub max_mp: i32,
    pub pairs: Vec<i32>,
}

/// Level, HP/MP and the 12 stats (base, bonus) of the client's own character, from its status object (the same class
/// as demons'): own character record +12 -> status (vtable 0x16CB904): +132 level (one byte: the 3 above it can hold
/// leftover bytes, e.g. Rokujuu 0x1927D661 = level 97), +136 MAX HP, +140 CURRENT HP, +144 MAX MP (u16), +146
/// CURRENT MP (u16) (the demons' status objects have them the other way round: HP, max HP, MP, max MP); one 4-byte
/// entry per CorrectTbl index from +176: +2 base, +4 bonus (int16), so STR..LUCK
/// are indexes 0-5 and CLS-R..Support 12-15, P.Def 19, M.Def 20. Checked against the open Information window (all 24
/// numbers and HP/MP equal, at full HP/MP). None when unreadable or when two own records disagree.
///
/// The order of the HP/MP words was found 2026-11-24 with HP and MP below the maximum: Rubito's HUD showed HP 589/709
/// and MP 0/264 while +136 = 709, +140 = 589 (counting down with the HP), +144 = 264, +146 = 0. It was read the other
/// way round before, which only worked at full HP and MP (both words equal); with either below the maximum the record
/// was thrown away and a snapshot fell back to the saved stats. The digitalized case that led to `digitalized` was the
/// same thing (Rubito + Shikigami: +136 = 1317 = the game's Max HP, +140 = 1134 = his current HP, not a "stale max
/// HP"). `_digitalized` is therefore unused; it stays so the callers and the C# signature are unchanged.
pub fn read_own_status(mem: &GameMemory, digitalized: bool) -> Option<OwnStatus> {
    let mut res: Option<OwnStatus> = None;
    for (r, buf) in mem.scan() {
        if r.base < 0x02000000 {
            continue;
        }
        let buf: &[u8] = &buf;
        let mut p = 0usize;
        while let Some(pp) = find_u32(buf, CHARACTER_VTABLE, p) {
            p = pp + 4;
            if pp + 16 > buf.len() {
                break;
            }
            if (u32_at(buf, pp + 8) & 0x100) == 0 {
                continue;
            }
            let st = u32_at(buf, pp + 12);
            let s = if st > 0x10000 { mem.read(st as i64, 264) } else { None };
            let Some(s) = s else { continue };
            if u32_at(&s, 0) != STATUS_VTABLE {
                continue;
            }
            let Some(o) = own_status_of(&s, digitalized) else { continue };
            if let Some(prev) = &res {
                if prev.pairs != o.pairs || prev.max_hp != o.max_hp {
                    return None;
                }
            }
            res = Some(o);
        }
    }
    res
}

/// [`read_own_status`] (not digitalized) from the own status object at `status` (found before, e.g. `OwnAt::status`):
/// one small read instead of a search. None when it isn't that object any more.
pub fn own_status_at(mem: &GameMemory, status: i64) -> Option<OwnStatus> {
    let s = mem.read(status, 264)?;
    if u32_at(&s, 0) != STATUS_VTABLE {
        return None;
    }
    own_status_of(&s, false)
}

/// The numbers [`read_own_status`] takes from one own-character status object (`s`: its first 264 bytes, vtable already
/// checked), or None when they can't be a live status.
pub(crate) fn own_status_of(s: &[u8], _digitalized: bool) -> Option<OwnStatus> {
    const IDX: [usize; 12] = [0, 1, 2, 3, 4, 5, 12, 13, 14, 15, 19, 20]; // STAT_NAMES order
    let mut pairs = vec![0i32; 24];
    for i in 0..12 {
        pairs[i * 2] = i16_at(s, 178 + IDX[i] * 4) as i32;
        pairs[i * 2 + 1] = i16_at(s, 180 + IDX[i] * 4) as i32;
    }
    let lvl = s[132] as i32;
    // The own character's words are max first, current second (the demons' are the other way round): +136 max HP,
    // +140 current HP, +144 max MP, +146 current MP. See [`read_own_status`].
    let mhp = i32_at(s, 136);
    let hp = i32_at(s, 140);
    let mmp = u16_at(s, 144) as i32;
    let mp = u16_at(s, 146) as i32;
    if lvl < 1 || lvl > 99 || mhp < 1 || hp < 0 {
        return None;
    }
    // The current values never really exceed the maximum; when the maximum has just dropped (a toggle switched on) the
    // current word can lag for a moment, which is no reason to drop the record.
    Some(OwnStatus { level: lvl, hp: hp.min(mhp), max_hp: mhp, mp: mp.min(mmp), max_mp: mmp, pairs })
}

/// The client's own character's alignment points (LNC), or None when unreadable: own character record +12 -> status
/// object (vtable 0x16CB904) +106 (int16). The same field in demons' status objects equals their LNC in the game
/// data (checked on 7 demons: Alilat -9600, Specter 5000, Poltergeist 5600, ...). Rubito: -4025, shown as Neutral.
pub fn read_lnc(mem: &GameMemory) -> Option<i32> {
    let mut res: Option<i32> = None;
    for (r, buf) in mem.scan() {
        if r.base < 0x02000000 {
            continue;
        }
        let buf: &[u8] = &buf;
        let mut p = 0usize;
        while let Some(pp) = find_u32(buf, CHARACTER_VTABLE, p) {
            p = pp + 4;
            if pp + 16 > buf.len() {
                break;
            }
            if (u32_at(buf, pp + 8) & 0x100) == 0 {
                continue;
            }
            let st = u32_at(buf, pp + 12);
            let s = if st > 0x10000 { mem.read(st as i64, 108) } else { None };
            let Some(s) = s else { continue };
            if u32_at(&s, 0) != STATUS_VTABLE {
                continue;
            }
            let v = i16_at(&s, 106) as i32;
            if res.is_some_and(|x| x != v) {
                return None; // two own records disagree: don't guess
            }
            res = Some(v);
        }
    }
    res
}

/// LAW / NEUTRAL / CHAOS from alignment points (server rule ActiveEntityState::CalculateLNCType).
pub fn lnc_name(lnc: i32) -> &'static str {
    if lnc >= 5000 {
        "CHAOS"
    } else if lnc <= -5000 {
        "LAW"
    } else {
        "NEUTRAL"
    }
}

/// The equipment objects of the client's own character (normally one).
fn own_equipment_objects(mem: &GameMemory) -> IndexSet<i64> {
    let mut own = IndexSet::new();
    for (_, buf) in mem.scan() {
        let buf: &[u8] = &buf;
        let mut p = 0usize;
        while let Some(pp) = find_u32(buf, CHARACTER_VTABLE, p) {
            p = pp + 4;
            if pp + 28 > buf.len() {
                break;
            }
            if i32_at(buf, pp + 4) != 1 {
                continue;
            }
            let flags = u32_at(buf, pp + 8);
            let ptr2 = u32_at(buf, pp + 16);
            let equip = u32_at(buf, pp + 20);
            if (flags & 0x100) == 0 || ptr2 == 0 || equip < 0x10000 {
                continue; // not the client's own character
            }
            own.insert(equip as i64);
        }
    }
    own
}

/// The 15 worn item ids in SLOT_NAMES order (0 = empty slot), or None when the structure isn't found.
pub fn read_worn_items(mem: &GameMemory) -> Option<Vec<i32>> {
    read_worn_items_in(mem, &own_equipment_objects(mem))
}

fn read_worn_items_in(mem: &GameMemory, own: &IndexSet<i64>) -> Option<Vec<i32>> {
    let mut result: Option<Vec<i32>> = None;
    for &equip in own {
        let Some(e) = mem.read(equip, 32) else { continue };
        if u32_at(&e, 0) != EQUIPMENT_VTABLE || i32_at(&e, 4) != 1 {
            continue;
        }
        let head = u32_at(&e, 24) as i64;
        let size = i32_at(&e, 28);
        if !(0..=15).contains(&size) {
            continue;
        }
        let Some(items) = walk_equip_map(mem, head, size) else { continue };
        if result.as_ref().is_some_and(|r| *r != items) {
            return None; // two different answers: don't guess
        }
        result = Some(items);
    }
    result
}

fn walk_equip_map(mem: &GameMemory, head: i64, size: i32) -> Option<Vec<i32>> {
    let hb = mem.read(head, 24)?;
    if hb[21] == 0 {
        return None;
    }
    let mut items = vec![0i32; 15];
    let mut found = 0;
    let mut seen: IndexSet<i64> = IndexSet::new();
    let mut stack: Vec<i64> = vec![u32_at(&hb, 4) as i64];
    while let Some(n) = stack.pop() {
        if n == 0 || n == head || !seen.insert(n) {
            continue;
        }
        let nb = mem.read(n, 24);
        let nb = nb.filter(|_| seen.len() <= 16)?;
        if nb[21] != 0 {
            continue;
        }
        let key = i32_at(&nb, 12);
        let value = i32_at(&nb, 16);
        if key < 0 || key > 14 || value <= 0 || items[SLOT_OF_EQUIP_TYPE[key as usize]] != 0 {
            return None;
        }
        items[SLOT_OF_EQUIP_TYPE[key as usize]] = value;
        found += 1;
        stack.push(u32_at(&nb, 0) as i64);
        stack.push(u32_at(&nb, 8) as i64);
    }
    if found == size { Some(items) } else { None }
}

// ---------- Tarot / soul enchant ids of the worn items: always present ----------
// Found 2026-11-23, after a gear change left the 56-byte gear grid showing two old items (state byte 01) while the
// new ones were worn, so no grid matched and enchant ids went missing.
//   equipment object +60 / +64: a fourth map {head, size} of the worn items' object ids (std::map<int, int64>: the
//       pair is 8-aligned, so +12 and +20 are padding). Node: +0 left, +4 parent, +8 right, +16 key = equip type
//       0..14, +24 that item's object id (int64; 0 = a slot that was emptied; never-used empty slots have no node),
//       +32 color (0 red, 1 black), +33 "is head" (1 only in the head node).
//       Fixed 2026-11-24: +20 was first read as an embedded item object's vtable (0x158EE68), but that address is code
//       (a jmp) and the word is padding left from the stack: nodes inserted later held the equipment object's address
//       there instead (Rubito, 4 of 15 nodes), so the walk gave up. The walk now checks the node's own color/head bytes.
//   item record (found by item id + object id; two copies, they agree from +20 on): the fields of comp_hack's
//       objects::Item (libcomp schema item.xml) in order:
//       +0 item id, +4 object id, +8 0, +12 stack count (u16) and two flag bytes (u16: 0x0101 in the copy that has the
//       durability, 0 in the other): every worn piece is a stack of 1 (flags 0x00000001 or 0x01010001); only the worn
//       Bullets are a bigger stack (Rubito's Bullets (Mind): 1,080 = 0x0438, so 0x00000438 / 0x01010438),
//       +17 durability as shown (only in the 0x0101 copy), +20 max durability (0 for bullets),
//       +26 tarot enchant id (int16), +28 soul enchant id (int16); 32767 = none,
//       +30 five modification slot effect ids (int16; 0 = no slot, 255 = open slot),
//       +44 basic effect item id (int32; the item whose stats it carries; -1 = none),
//       +48 special effect item id (int32; -1 = none), +52 three fusion great-success bonuses (int8).
// Checked on Rubito: all 15 slots equal the enchants named in the item tooltips, including the two the grid had wrong;
// and on Rokujuu (6 empty slots, no gear grid in that client). Sources, mods and fuse bonuses checked against Rubito's
// tooltips (Spiral Ring License = Christmas Citrine Ring+5's stats; Levi Blaster fuse 50/50/50 = +45 LNG-R/Spell/Support).
//
// The Bullets (found 2026-12-05, issues #11 and #12: "item records read, 14 of 15 (missing: Bullets: other flags)").
// Bullets are the one worn item that is a stack, and the word at +12 is the stack count in its low half
// (`memmap` found the same field in the bag's nodes: node +40, `notes\memory-map\known.tsv`). Rubito wearing Bullets
// (Mind) (2719): three copies, 0x01010438, 0x01010438 and 0x00000438 (1,080 bullets), everything else as for the gear:
// tarot 0, soul 0, five mods 0, basic and special -1, fuse 0, max durability 0 (a bullet has none), item 2719's stack
// size in the item data is 3000. Checked against the bag's nodes (same object id, same count): Bullets G worn = 2,998
// in the record and "x2998" in the bag listing, Bullets (Mind) 1,080 both; Cursed Bullet (Buster), a stack of 1, read
// before with the same zero fields. No other equipment has a stack size above 1 in the item data; the biggest bullets stack
// is 50,000 (ItemData.xml `stackSize`). A stack count above 1 is therefore taken only in the Bullets slot, and only
// when the rest of the record is in range ([`bullets_record_in_range`]).
/// The Bullets' slot in SLOT_NAMES order.
const BULLETS_SLOT: usize = 1;
/// The biggest stack size of any bullets item in the game's item data (ItemData.xml, `stackSize`).
const BULLETS_MAX_STACK: u32 = 50_000;

/// The stack count of an item record (its flags word's low half) and the two flag bytes (its high half).
fn stack_and_marks(flags: u32) -> (u32, u32) {
    (flags & 0xFFFF, flags >> 16)
}

/// Whether the word at +12 of the record at `pp` is one of the known forms for the item worn in `slot`: a stack of 1
/// with the flag bytes 0x0000 or 0x0101 (every worn item), or, for the Bullets only, a bigger stack with those flag
/// bytes and a record whose other fields are in range.
fn known_flags(buf: &[u8], pp: usize, slot: usize) -> bool {
    let (count, marks) = stack_and_marks(u32_at(buf, pp + 12));
    if marks != 0 && marks != 0x0101 {
        return false;
    }
    count == 1 || (slot == BULLETS_SLOT && count <= BULLETS_MAX_STACK && count > 0 && bullets_record_in_range(buf, pp))
}

/// What a bullets record's other fields must look like (a bullets item has no tarot, soul, mod slots or fusion):
/// tarot and soul ids not negative, the five mods 0 or an id up to 255, the two source items -1 or an item id, the
/// three fusion bonuses not negative. Keeps an unrelated structure that happens to start with the same item id and
/// object id from being taken for the record.
fn bullets_record_in_range(buf: &[u8], pp: usize) -> bool {
    i16_at(buf, pp + 26) >= 0
        && i16_at(buf, pp + 28) >= 0
        && (0..5).all(|i| u16_at(buf, pp + 30 + i * 2) <= 255)
        && (-1..=1_000_000).contains(&i32_at(buf, pp + 44))
        && (-1..=1_000_000).contains(&i32_at(buf, pp + 48))
        && (0..3).all(|i| (buf[pp + 52 + i] as i8) >= 0)
}

/// Why a worn slot's record wasn't read: the check that failed, as a short phrase for the log (never anything from
/// memory). The strongest one is kept per slot.
const UNREAD_NOT_FOUND: &str = "not found";
/// The item id and the full object id matched, but the word at +12 (stack count and flag bytes) is not one of the
/// known forms (see [`known_flags`]).
const UNREAD_FLAGS: &str = "other flags";
/// Two copies of the record in memory disagree on more than the durability (the old copy of a re-modded item, say).
pub const UNREAD_COPIES: &str = "copies disagree";

/// What looking for the worn items' records found: `read` is the record of each worn slot (None for an empty slot and
/// for a worn slot whose record wasn't read), `unread` lists the worn slots without one, each with the check that failed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WornRecords {
    read: Vec<Option<WornItem>>,
    unread: Vec<(usize, &'static str)>,
}

/// Collects the worn items' records from memory buffers, slot by slot: a slot whose record can't be read
/// unambiguously (not found, or two copies that disagree) is left out alone; the others are kept.
struct RecordScan<'a> {
    worn: &'a [i32],
    /// (item id, object id) -> slot, from the equipment object's object-id map
    obj_of: &'a std::collections::HashMap<(i32, u64), usize>,
    ids: Vec<i32>,
    lo: i32,
    hi: i32,
    res: Vec<Option<WornItem>>,
    other_flags: [bool; 15],
    conflict: [bool; 15],
    /// with Some: where each record taken was found (the buffer's address is `base`), for [`GearRecordCache`]
    found_at: Option<Vec<((i32, u64), i64)>>,
    base: i64,
}

impl<'a> RecordScan<'a> {
    fn new(worn: &'a [i32], obj_of: &'a std::collections::HashMap<(i32, u64), usize>) -> RecordScan<'a> {
        // Every record wanted starts with a worn item's id (+0 is the key's item id), so a vectorised range check on the
        // ids skips almost all of memory; the exact id test then drops the in-range strangers. Same hits, same order, as
        // the old step-by-4 loop over every offset (~0.45 s of a snapshot).
        let ids: Vec<i32> = obj_of.keys().map(|&(id, _)| id).collect();
        let (lo, hi) = (ids.iter().copied().min().unwrap_or(1), ids.iter().copied().max().unwrap_or(0));
        RecordScan { worn, obj_of, ids, lo, hi, res: vec![None; 15], other_flags: [false; 15], conflict: [false; 15], found_at: None, base: 0 }
    }

    /// Looks through one buffer (a region of the game's memory, or any bytes) for records.
    fn feed(&mut self, buf: &[u8]) {
        let mut p = 0usize;
        while let Some(pp) = find_i32_in_range(buf, self.lo, self.hi, p) {
            p = pp + 4;
            if pp + 56 > buf.len() {
                break;
            }
            if !self.ids.contains(&i32_at(buf, pp)) {
                continue;
            }
            let obj = u32_at(buf, pp + 4) as u64 | (u32_at(buf, pp + 8) as u64) << 32;
            let Some(&k) = self.obj_of.get(&(i32_at(buf, pp), obj)) else { continue };
            let marks = stack_and_marks(u32_at(buf, pp + 12)).1;
            if !known_flags(buf, pp, k) {
                self.other_flags[k] = true; // this item's own record (item id and object id), in a form not known
                continue;
            }
            if let Some(f) = &mut self.found_at {
                f.push(((i32_at(buf, pp), obj), self.base + pp as i64));
            }
            if self.conflict[k] {
                continue;
            }
            let src = |v: i32| if v <= 0 { 0 } else { v };
            let mut w = WornItem {
                id: self.worn[k],
                tarot: ench(i16_at(buf, pp + 26)),
                soul: ench(i16_at(buf, pp + 28)),
                basic: src(i32_at(buf, pp + 44)),
                special: src(i32_at(buf, pp + 48)),
                mods: (0..5).map(|i| u16_at(buf, pp + 30 + i * 2) as i32).collect(),
                fuse: (0..3).map(|i| buf[pp + 52 + i] as i8 as i32).collect(),
                durability: if marks == 0x0101 { buf[pp + 17] as i32 } else { -1 },
                max_durability: buf[pp + 20] as i8 as i32,
            };
            if let Some(old) = &self.res[k] {
                // Copies must agree on everything but durability (only one copy has it): otherwise don't guess.
                // That slot alone is left unread; the other slots' records are their own.
                if old.tarot != w.tarot || old.soul != w.soul || old.basic != w.basic || old.special != w.special || old.mods != w.mods || old.fuse != w.fuse {
                    self.conflict[k] = true;
                    self.res[k] = None;
                    continue;
                }
                if w.durability < 0 {
                    w.durability = old.durability;
                }
            }
            self.res[k] = Some(w);
        }
    }

    fn finish(self) -> WornRecords {
        let mut unread = Vec::new();
        for k in 0..15 {
            if self.worn[k] > 0 && self.res[k].is_none() {
                unread.push((k, if self.conflict[k] { UNREAD_COPIES } else if self.other_flags[k] { UNREAD_FLAGS } else { UNREAD_NOT_FOUND }));
            }
        }
        WornRecords { read: self.res, unread }
    }
}

/// The full record of each worn item, in SLOT_NAMES order (None for empty slots and for slots whose record can't be
/// read unambiguously: those are listed in `unread`). Err when nothing can be read at all: no worn slot has a record, or
/// the equipment object or its maps aren't as expected.
/// Err says which check failed (for the log and the self-check; nothing from memory in it).
///
/// The records are taken slot by slot: one item whose record isn't found (or has two copies that disagree) no longer
/// takes every other slot's details with it.
///
/// The object id is compared in full (64 bits: the node's +24 int64 against the record's +4 low / +8 high word). It
/// was first required to fit in 32 bits with +8 = 0, which held on the clients checked but is not a rule of the game.
/// When the client holds more than one equipment object for the own character, each is tried and they must agree.
fn read_worn_details(mem: &GameMemory, own: &IndexSet<i64>, worn: &[i32]) -> Result<WornRecords, &'static str> {
    if own.is_empty() {
        return Err("no own equipment object");
    }
    let mut obj_of: Option<std::collections::HashMap<(i32, u64), usize>> = None;
    let mut why = "";
    for &equip in own {
        match worn_object_ids(mem, equip, worn) {
            Ok(m) => {
                if obj_of.as_ref().is_some_and(|o| *o != m) {
                    return Err("two equipment objects disagree");
                }
                obj_of = Some(m);
            }
            Err(e) => why = e,
        }
    }
    let Some(obj_of) = obj_of else { return Err(why) };
    let mut scan = RecordScan::new(worn, &obj_of);
    for (_, buf) in mem.scan() {
        scan.feed(&buf);
    }
    accept(scan.finish(), worn)
}

/// One worn item's record exactly as it sits in memory: the first 64 bytes, every copy found.
#[derive(Debug, Clone)]
pub struct RawWornRecord {
    /// This tool's slot (SLOT_NAMES order).
    pub slot: usize,
    pub item: i32,
    pub address: i64,
    pub bytes: Vec<u8>,
}

/// For tools that look at the record layout (`cargo run --release -p imagine --example worn_record_bytes`): every record
/// whose item id and full object id match a worn item, whatever its flags word says, with its first 64 bytes. Read only,
/// not used by the app.
pub fn raw_worn_records(mem: &GameMemory) -> Result<Vec<RawWornRecord>, &'static str> {
    let equips = own_equipment_objects(mem);
    let worn = read_worn_items_in(mem, &equips).ok_or("worn items not found")?;
    let mut obj_of = None;
    let mut why = "no own equipment object";
    for &equip in &equips {
        match worn_object_ids(mem, equip, &worn) {
            Ok(m) => obj_of = Some(m),
            Err(e) => why = e,
        }
    }
    let obj_of = obj_of.ok_or(why)?;
    let mut res = Vec::new();
    for (r, buf) in mem.scan() {
        let buf: &[u8] = &buf;
        let mut p = 0usize;
        while p + 64 <= buf.len() {
            let pp = p;
            p += 4;
            let id = i32_at(buf, pp);
            if id <= 0 {
                continue;
            }
            let obj = u32_at(buf, pp + 4) as u64 | (u32_at(buf, pp + 8) as u64) << 32;
            if let Some(&slot) = obj_of.get(&(id, obj)) {
                res.push(RawWornRecord { slot, item: id, address: r.base + pp as i64, bytes: buf[pp..pp + 64].to_vec() });
            }
        }
    }
    Ok(res)
}

/// A read with at least one record is kept, slot by slot. A read with none (while something is worn) is an error:
/// something about this client or character is different as a whole, and the caller falls back as before.
fn accept(found: WornRecords, worn: &[i32]) -> Result<WornRecords, &'static str> {
    let worn_count = worn.iter().filter(|&&i| i > 0).count();
    if worn_count > 0 && found.unread.len() == worn_count {
        return Err(if found.unread.iter().any(|u| u.1 == UNREAD_FLAGS) { "no item record with known flags" } else { "no item record found" });
    }
    Ok(found)
}

/// The own character's equipment objects (one pass over memory), for [`gear_signature`] to read again cheaply.
pub fn own_equipment_at(mem: &GameMemory) -> Vec<i64> {
    own_equipment_objects(mem).into_iter().collect()
}

/// What the character wears, cheaply (a few small reads of the equipment objects found by [`own_equipment_at`]): per
/// slot (SLOT_NAMES order) the item id and that piece's object id (0 for an empty slot). Another piece in a slot changes
/// it, also the same item with other enchants (another object). None when the objects can't be read (they moved: find
/// them again).
pub fn gear_signature(mem: &GameMemory, equips: &[i64]) -> Option<Vec<(i32, u64)>> {
    let own: IndexSet<i64> = equips.iter().copied().collect();
    let worn = read_worn_items_in(mem, &own)?;
    let mut sig: Vec<(i32, u64)> = worn.iter().map(|&i| (i, 0)).collect();
    for &equip in equips {
        if let Ok(objs) = worn_object_ids(mem, equip, &worn) {
            for ((_, obj), slot) in objs {
                sig[slot].1 = obj;
            }
            return Some(sig);
        }
    }
    None
}

/// Where each worn piece's record was found ((item id, object id) -> every copy's address), kept by Capture live so
/// a gear switch between pieces seen before re-reads those records instead of searching all memory for them
/// ([`live_gear_known`]).
#[derive(Debug, Clone, Default)]
pub struct GearRecordCache {
    addrs: std::collections::HashMap<(i32, u64), Vec<i64>>,
}

/// [`live_gear`] from the equipment objects already found (`equips`, from [`own_equipment_at`]) and the records'
/// addresses seen before (`cache`): when every worn piece's record is known, only those few records are read again
/// (the same checks as the search: item id, full object id, flags, copies agreeing); otherwise all memory is searched
/// once, as [`live_gear`] does, and where each record was found is kept. A copy of a record that appears elsewhere
/// later (a piece re-enchanted during the capture) is not seen until a piece is missing or a whole snapshot is taken.
/// Falls back to [`live_gear`] when a worn slot's record can't be read this way.
pub fn live_gear_known(mem: &GameMemory, equips: &[i64], cache: &mut GearRecordCache) -> Option<GearGrid> {
    let own: IndexSet<i64> = equips.iter().copied().collect();
    let worn = read_worn_items_in(mem, &own)?;
    let mut obj_of: Option<std::collections::HashMap<(i32, u64), usize>> = None;
    for &equip in &own {
        if let Ok(m) = worn_object_ids(mem, equip, &worn) {
            if obj_of.as_ref().is_some_and(|o| *o != m) {
                return live_gear(mem);
            }
            obj_of = Some(m);
        }
    }
    let Some(obj_of) = obj_of else { return live_gear(mem) };
    let grid_of = |found: WornRecords| GearGrid {
        address: 0,
        ids: worn.clone(),
        tarot: found.read.iter().map(|d| d.as_ref().map_or(0, |d| d.tarot)).collect(),
        soul: found.read.iter().map(|d| d.as_ref().map_or(0, |d| d.soul)).collect(),
        matched: worn.iter().filter(|&&i| i > 0).count() as i32,
        newest_ms: 0,
        details: Some(found.read),
        details_missing: None,
        details_unread: Vec::new(),
    };
    if obj_of.keys().all(|k| cache.addrs.contains_key(k)) {
        let mut scan = RecordScan::new(&worn, &obj_of);
        for k in obj_of.keys() {
            for &a in &cache.addrs[k] {
                if let Some(b) = mem.read(a, 64) {
                    scan.feed(&b);
                }
            }
        }
        let found = scan.finish();
        if found.unread.is_empty() {
            return Some(grid_of(found));
        }
    }
    let mut scan = RecordScan::new(&worn, &obj_of);
    scan.found_at = Some(Vec::new());
    for (r, buf) in mem.scan() {
        scan.base = r.base;
        scan.feed(&buf);
    }
    for (k, a) in scan.found_at.take().unwrap_or_default() {
        let v = cache.addrs.entry(k).or_default();
        if !v.contains(&a) {
            v.push(a);
        }
    }
    let found = scan.finish();
    if found.unread.is_empty() { Some(grid_of(found)) } else { live_gear(mem) }
}

/// The worn-items object-id map of one equipment object (equipment +60 / +64, see above): (item id, object id) -> slot.
fn worn_object_ids(mem: &GameMemory, equip: i64, worn: &[i32]) -> Result<std::collections::HashMap<(i32, u64), usize>, &'static str> {
    let e = mem.read(equip, 68).ok_or("equipment object unreadable")?;
    if u32_at(&e, 0) != EQUIPMENT_VTABLE {
        return Err("equipment object unreadable");
    }
    let head = u32_at(&e, 60) as i64;
    let size = i32_at(&e, 64);
    if head < 0x10000 || !(0..=15).contains(&size) {
        return Err("object-id map not found");
    }
    let hb = mem.read(head, 34).ok_or("object-id map not found")?;
    if hb[33] != 1 {
        return Err("object-id map not found"); // not a map head
    }
    let mut obj_of = std::collections::HashMap::new();
    let mut seen: IndexSet<i64> = IndexSet::new();
    let mut stack: Vec<i64> = vec![u32_at(&hb, 4) as i64];
    while let Some(n) = stack.pop() {
        if n == 0 || n == head || !seen.insert(n) {
            continue;
        }
        let nb = mem.read(n, 34).ok_or("object-id map node unreadable")?;
        // a real node: not the head, red or black
        if seen.len() > 16 || nb[33] != 0 || nb[32] > 1 {
            return Err("object-id map node not as expected");
        }
        let key = i32_at(&nb, 16);
        let obj = u32_at(&nb, 24) as u64 | (u32_at(&nb, 28) as u64) << 32;
        if !(0..=14).contains(&key) {
            return Err("object-id map node not as expected");
        }
        let slot = SLOT_OF_EQUIP_TYPE[key as usize];
        if (obj == 0) != (worn[slot] <= 0) {
            return Err("object-id map differs from the worn items"); // object 0 = slot emptied
        }
        if obj != 0 {
            obj_of.insert((worn[slot], obj), slot);
        }
        stack.push(u32_at(&nb, 0) as i64);
        stack.push(u32_at(&nb, 8) as i64);
    }
    if seen.len() as i32 != size || obj_of.len() != worn.iter().filter(|&&i| i > 0).count() {
        return Err("object-id map differs from the worn items");
    }
    Ok(obj_of)
}

// ---------- Expertise tree: always present ----------
// Binary tree nodes: +0 left, +4 parent, +8 right, +12 key, +16 id (== key), +20 points (10000 per rank), +28 class, +32 rank.
// A 0-point node has the signature (k, k, 0, 256+k) at +12. Find one, climb to the head (key not a valid id), walk from head+4.
pub fn read_expertise_points(mem: &GameMemory) -> IndexMap<i32, i32> {
    for (r, buf) in mem.scan() {
        let buf: &[u8] = &buf;
        let mut p = 12usize;
        while p + 16 <= buf.len() {
            let pp = p;
            p += 4;
            let k = i32_at(buf, pp);
            if !(1..=37).contains(&k) {
                continue;
            }
            if i32_at(buf, pp + 4) != k || i32_at(buf, pp + 8) != 0 || i32_at(buf, pp + 12) != 256 + k {
                continue;
            }
            if let Some(result) = walk_expertise(mem, r.base + pp as i64 - 12) {
                return result;
            }
        }
    }
    IndexMap::new()
}

fn walk_expertise(mem: &GameMemory, node: i64) -> Option<IndexMap<i32, i32>> {
    let mut cur = node;
    let mut head = 0i64;
    for _ in 0..64 {
        let b = mem.read(cur, 20)?;
        let key = i32_at(&b, 12);
        let id = i32_at(&b, 16);
        if key < 0 || key > 63 || key != id {
            head = cur;
            break;
        }
        cur = u32_at(&b, 4) as i64;
    }
    if head == 0 {
        return None;
    }
    let hb = mem.read(head, 12)?;
    let mut res: IndexMap<i32, i32> = IndexMap::new();
    let mut seen: IndexSet<i64> = IndexSet::new();
    let mut stack: Vec<i64> = vec![u32_at(&hb, 4) as i64];
    while !stack.is_empty() && res.len() < 128 {
        let n = stack.pop().unwrap_or(0);
        if n == 0 || n == head || !seen.insert(n) {
            continue;
        }
        let nb = mem.read(n, 36)?;
        let key = i32_at(&nb, 12);
        let id = i32_at(&nb, 16);
        let pts = i32_at(&nb, 20);
        if key != id || key < 0 || key > 63 || pts < 0 || pts > 2_000_000 {
            return None;
        }
        res.insert(key, pts);
        stack.push(u32_at(&nb, 0) as i64);
        stack.push(u32_at(&nb, 8) as i64);
    }
    if res.len() >= 30 { Some(res) } else { None }
}

// ---------- Equipment-set table: static game data ----------
// int32 count, then 80-byte records: [setId][15 piece item ids, slot order][4 tokusei ids].
// Two-or-more-piece entries are sets; one-piece entries are the item's appearance bonus.
// Anchor: set 2021 (Resolute) = 2021, 0, 0, 0, 48002, 37286, 24359.
pub fn read_set_table(mem: &GameMemory) -> Option<Vec<SetRecord>> {
    let hit = mem.find_seq(&[2021, 0, 0, 0, 48002, 37286, 24359], 4, 1);
    if hit.is_empty() {
        return None;
    }
    const SPAN: i64 = 80 * 3000;
    let buf = mem.read(hit[0] - SPAN, (SPAN * 2) as usize)?;
    let at = |i: i64| -> i32 { i32_at(&buf, (SPAN + i * 80) as usize) };
    let mut lo: i64 = 0;
    while SPAN + (lo - 1) * 80 >= 0 && at(lo - 1) > 0 && at(lo - 1) < at(lo) {
        lo -= 1;
    }
    let count = i32_at(&buf, (SPAN + lo * 80 - 4) as usize) as i64;
    if count <= 0 || SPAN + (lo + count) * 80 > buf.len() as i64 {
        return None;
    }
    let mut sets = Vec::with_capacity(count as usize);
    for i in lo..lo + count {
        let o = (SPAN + i * 80) as usize;
        let pieces: Vec<i32> = (0..15).map(|k| i32_at(&buf, o + 4 + k * 4)).collect();
        let mut tok = Vec::new();
        for k in 0..4 {
            let t = i32_at(&buf, o + 64 + k * 4);
            if t != 0 {
                tok.push(t);
            }
        }
        sets.push(SetRecord { id: i32_at(&buf, o), pieces, tokusei: tok });
    }
    Some(sets)
}

#[cfg(test)]
mod own_status_tests {
    use super::*;

    /// Rubito's 12 stats (base, bonus) from the 2026-11-24 02:22 snapshot, in STAT_NAMES order.
    const PAIRS: [i32; 24] = [1, 109, 1, 65, 1, 66, 82, 66, 99, 156, 53, 33, 64, 71, 182, 362, 87, 141, 128, 45, 67, 7, 74, 16];

    /// A status object as the game holds it: the words at +136 / +140 / +144 / +146 as they sit in memory.
    fn status(level: u8, w136: i32, w140: i32, w144: u16, w146: u16) -> Vec<u8> {
        const IDX: [usize; 12] = [0, 1, 2, 3, 4, 5, 12, 13, 14, 15, 19, 20];
        let mut s = vec![0u8; 264];
        s[0..4].copy_from_slice(&STATUS_VTABLE.to_le_bytes());
        s[132] = level;
        s[136..140].copy_from_slice(&w136.to_le_bytes());
        s[140..144].copy_from_slice(&w140.to_le_bytes());
        s[144..146].copy_from_slice(&w144.to_le_bytes());
        s[146..148].copy_from_slice(&w146.to_le_bytes());
        for i in 0..12 {
            s[178 + IDX[i] * 4..180 + IDX[i] * 4].copy_from_slice(&(PAIRS[i * 2] as i16).to_le_bytes());
            s[180 + IDX[i] * 4..182 + IDX[i] * 4].copy_from_slice(&(PAIRS[i * 2 + 1] as i16).to_le_bytes());
        }
        s
    }

    /// Rubito on 2026-11-24 (client1, not digitalized, Alilat summoned, a few MP-draining toggles on): the game's own
    /// HUD showed HP 589/709 and MP 0/264 while the status object held +136 = 709, +140 = 589 (it counted down 60
    /// every ~2.8 s: 709, 649, 589, ...), +144 = 264, +146 = 0. So +136 is the MAX HP and +140 the CURRENT HP, +144 the
    /// max MP and +146 the current MP. The reader took them the other way round and threw the record away whenever
    /// HP or MP was below the maximum, so a snapshot fell back to the saved stats (and the page said "digitalized").
    #[test]
    fn damaged_character_with_no_mp_is_read() {
        for digitalized in [false, true] {
            let o = own_status_of(&status(95, 709, 589, 264, 0), digitalized).expect("a live status, not a rejected one");
            assert_eq!((o.level, o.hp, o.max_hp, o.mp, o.max_mp), (95, 589, 709, 0, 264));
            assert_eq!(o.pairs, PAIRS.to_vec());
        }
    }

    /// Rubito + Shikigami digitalized (2026-11-23): +136 held 1317 and +140 1134; the game's Max HP was 1317 (checked
    /// against the digitalize formula), so 1134 is the current HP, not a "stale max HP". Same answer digitalized or not.
    #[test]
    fn digitalized_hp_below_the_maximum() {
        for digitalized in [false, true] {
            let o = own_status_of(&status(95, 1317, 1134, 453, 453), digitalized).expect("readable");
            assert_eq!((o.hp, o.max_hp, o.mp, o.max_mp), (1134, 1317, 453, 453));
        }
    }

    /// The 02:22 snapshot, taken at full HP and MP: both words equal.
    #[test]
    fn full_hp_and_mp() {
        let o = own_status_of(&status(95, 1063, 1063, 264, 264), false).expect("readable");
        assert_eq!((o.hp, o.max_hp, o.mp, o.max_mp), (1063, 1063, 264, 264));
    }

    /// Current values never go above the maximum: when the maximum has just dropped (a toggle switched on) the
    /// current word can lag for a moment; that is not a reason to throw the record away.
    #[test]
    fn current_above_the_maximum_is_clamped() {
        let o = own_status_of(&status(95, 709, 1063, 264, 300), false).expect("readable");
        assert_eq!((o.hp, o.max_hp, o.mp, o.max_mp), (709, 709, 264, 264));
    }

    #[test]
    fn garbage_is_still_rejected() {
        assert!(own_status_of(&status(0, 709, 589, 264, 0), false).is_none(), "level 0");
        assert!(own_status_of(&status(100, 709, 589, 264, 0), false).is_none(), "level 100");
        assert!(own_status_of(&status(95, 0, 0, 264, 0), false).is_none(), "no max HP");
        assert!(own_status_of(&status(95, 709, -1, 264, 0), false).is_none(), "negative HP");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_mapping_roundtrips() {
        for slot in 0..15 {
            let t = equip_type_of_slot(slot);
            assert_eq!(SLOT_OF_EQUIP_TYPE[t as usize] as i32, slot);
        }
        assert_eq!(equip_type_of_slot(99), -1);
        assert_eq!(equip_type_of_slot(0), 13); // Weapon
    }

    #[test]
    fn lnc_names() {
        assert_eq!(lnc_name(5000), "CHAOS");
        assert_eq!(lnc_name(-5000), "LAW");
        assert_eq!(lnc_name(-4025), "NEUTRAL");
    }

    #[test]
    fn gear_sig_bounds() {
        let b = vec![0u8; 10];
        assert!(!gear_sig(&b, -56));
        assert!(!gear_sig(&b, 0));
    }

    #[test]
    fn name_bytes_encode_ascii_as_is_and_the_rest_as_shift_jis() {
        assert_eq!(name_bytes("Chidori Y."), b"Chidori Y.".to_vec());
        assert_eq!(name_bytes("Ab\u{3042}"), vec![b'A', b'b', 0x82, 0xA0]);
        assert_eq!(name_bytes("\u{1F600}"), vec![b'?']); // no Shift-JIS code
    }

    /// The name field of a status object: 64 bytes, zero-padded.
    fn field(name: &[u8]) -> Vec<u8> {
        let mut f = vec![0u8; 64];
        f[..name.len()].copy_from_slice(name);
        f
    }

    /// 2026-11-24: "Chidori Y." was never found because the old check took only 0x21-0x7E (no space).
    #[test]
    fn names_with_spaces_and_symbols_are_read() {
        for n in ["Chidori Y.", "A B", "Name.", "a:b", "a-b_c", "O'Neil", "Ab Cd Ef", "Name ", " Name", "x,y;z", "A\\B", "a\"b"] {
            let (got, len) = parse_name(&field(n.as_bytes())).unwrap_or_else(|| panic!("{n:?} refused"));
            assert_eq!((got.as_str(), len), (n, n.len()));
        }
        // plain names still read the same
        assert_eq!(parse_name(&field(b"Rubito")), Some(("Rubito".to_string(), 6)));
        assert_eq!(parse_name(&field(b"Accsquad5")), Some(("Accsquad5".to_string(), 9)));
        // a full 64-byte field with no terminator is too long to be a name
        assert_eq!(parse_name(&[b'a'; 64]), None);
    }

    #[test]
    fn non_ascii_names_read_as_shift_jis() {
        // two kanji (Shift-JIS 96BC 914F), and a mixed name
        assert_eq!(parse_name(&field(&[0x96, 0xBC, 0x91, 0x4F])), Some(("\u{540D}\u{524D}".to_string(), 4)));
        assert_eq!(parse_name(&field(&[b'A', b' ', 0x82, 0xA0])), Some(("A \u{3042}".to_string(), 4)));
        // what name_bytes writes, parse_name reads back
        for n in ["\u{540D}\u{524D}", "A \u{3042}\u{30AB}.", "Chidori Y."] {
            assert_eq!(parse_name(&field(&name_bytes(n))).map(|x| x.0).as_deref(), Some(n));
        }
        // a lone lead byte is a bad sequence, not a name
        assert_eq!(parse_name(&field(&[b'A', 0x81])), None);
    }

    #[test]
    fn things_that_are_not_names_are_refused() {
        assert_eq!(parse_name(&field(b"")), None);
        assert_eq!(parse_name(&field(b"   ")), None);
        assert_eq!(parse_name(&field(b"ab\x01cd")), None);
        assert_eq!(parse_name(&field(b"ab\x7Fcd")), None);
        assert_eq!(parse_name(&field(&[b'a'; 40])), None);
    }

    /// The whole own-record path: a status object with a spaced name is taken as the logged-in character.
    #[test]
    fn own_record_with_a_spaced_name() {
        let mut s = vec![0u8; 136];
        s[0..4].copy_from_slice(&STATUS_VTABLE.to_le_bytes());
        s[8..18].copy_from_slice(b"Chidori Y.");
        s[132] = 87;
        assert_eq!(own_name_and_level(&s), Some(("Chidori Y.".to_string(), 87)));
        s[132] = 0;
        assert_eq!(own_name_and_level(&s), None);
    }
}

#[cfg(test)]
mod record_tests {
    use super::*;
    use std::collections::HashMap;

    /// 3 worn items: Weapon (100, object 1001), Ring (200, object 1002), Face (300, object 1003).
    fn worn() -> Vec<i32> {
        let mut w = vec![0; 15];
        w[0] = 100;
        w[2] = 200;
        w[6] = 300;
        w
    }

    fn objects() -> HashMap<(i32, u64), usize> {
        HashMap::from([((100, 1001), 0), ((200, 1002), 2), ((300, 1003), 6)])
    }

    /// One item record as the client keeps it, written to the end of `buf` (64 bytes, 4-aligned).
    fn put(buf: &mut Vec<u8>, id: i32, obj: u64, flags: u32, tarot: i16, mods: [u16; 5], durability: u8) {
        let mut r = [0u8; 64];
        r[0..4].copy_from_slice(&id.to_le_bytes());
        r[4..8].copy_from_slice(&(obj as u32).to_le_bytes());
        r[8..12].copy_from_slice(&((obj >> 32) as u32).to_le_bytes());
        r[12..16].copy_from_slice(&flags.to_le_bytes());
        r[17] = durability;
        r[20] = 50;
        r[26..28].copy_from_slice(&tarot.to_le_bytes());
        r[28..30].copy_from_slice(&32767i16.to_le_bytes());
        for (i, m) in mods.iter().enumerate() {
            r[30 + i * 2..32 + i * 2].copy_from_slice(&m.to_le_bytes());
        }
        r[44..48].copy_from_slice(&(-1i32).to_le_bytes());
        r[48..52].copy_from_slice(&(-1i32).to_le_bytes());
        r[52..55].copy_from_slice(&[10, 20, 30]);
        buf.extend_from_slice(&r);
    }

    fn scan(buf: &[u8]) -> WornRecords {
        let (w, o) = (worn(), objects());
        let mut s = RecordScan::new(&w, &o);
        s.feed(buf);
        s.finish()
    }

    #[test]
    fn one_missing_record_leaves_the_other_slots_read() {
        let mut buf = vec![0u8; 128];
        put(&mut buf, 100, 1001, 0x0000_0001, 5, [1, 2, 3, 4, 5], 0);
        put(&mut buf, 200, 1002, 0x0101_0001, 7, [0, 0, 0, 0, 255], 41);
        // the Face's own record (right item id and object id), in a form the reader doesn't know
        put(&mut buf, 300, 1003, 0x0000_0003, 9, [0; 5], 0);
        let r = scan(&buf);
        assert_eq!(r.unread, vec![(6, UNREAD_FLAGS)]);
        assert!(r.read[6].is_none());
        let weapon = r.read[0].as_ref().expect("weapon");
        assert_eq!((weapon.id, weapon.tarot, weapon.soul, weapon.durability, weapon.max_durability), (100, 5, 0, -1, 50));
        assert_eq!((weapon.basic, weapon.special), (0, 0));
        assert_eq!(weapon.mods, vec![1, 2, 3, 4, 5]);
        assert_eq!(weapon.fuse, vec![10, 20, 30]);
        let ring = r.read[2].as_ref().expect("ring");
        assert_eq!((ring.id, ring.tarot, ring.durability), (200, 7, 41));
        // empty slots have no record and are not unread
        assert!(r.read[1].is_none() && r.read[3].is_none());
    }

    #[test]
    fn a_slot_nothing_matches_is_not_found() {
        let mut buf = vec![0u8; 64];
        put(&mut buf, 100, 1001, 1, 5, [0; 5], 0);
        // another instance of the Ring's item (other object id): not this worn piece's record
        put(&mut buf, 200, 5555, 1, 7, [0; 5], 0);
        let r = scan(&buf);
        assert_eq!(r.unread, vec![(2, UNREAD_NOT_FOUND), (6, UNREAD_NOT_FOUND)]);
        assert!(r.read[0].is_some());
    }

    #[test]
    fn a_big_object_id_matches_in_full() {
        let w = worn();
        let o = HashMap::from([((100, 0x1_0000_0000u64 | 1001), 0usize)]);
        let mut buf = vec![0u8; 64];
        put(&mut buf, 100, 1001, 1, 5, [0; 5], 0); // same low word, high word 0: another object
        let mut s = RecordScan::new(&w[..], &o);
        s.feed(&buf);
        assert!(s.res[0].is_none());
        let mut buf = vec![0u8; 64];
        put(&mut buf, 100, 0x1_0000_0000u64 | 1001, 1, 5, [0; 5], 0);
        s.feed(&buf);
        assert!(s.res[0].is_some());
    }

    #[test]
    fn two_copies_of_one_record_merge_and_keep_the_durability() {
        let mut buf = vec![0u8; 64];
        put(&mut buf, 100, 1001, 0x0000_0001, 5, [1, 2, 3, 4, 5], 0);
        put(&mut buf, 100, 1001, 0x0101_0001, 5, [1, 2, 3, 4, 5], 33);
        put(&mut buf, 100, 1001, 0x0000_0001, 5, [1, 2, 3, 4, 5], 0); // the copy without durability comes last
        let r = scan(&buf);
        assert_eq!(r.read[0].as_ref().map(|w| w.durability), Some(33));
        assert!(r.unread.iter().all(|u| u.0 != 0));
    }

    #[test]
    fn copies_that_disagree_leave_that_slot_alone() {
        let mut buf = vec![0u8; 64];
        put(&mut buf, 100, 1001, 1, 5, [1, 2, 3, 4, 5], 0);
        put(&mut buf, 100, 1001, 1, 5, [9, 2, 3, 4, 5], 0); // another mod: the old copy of a re-modded item, say
        put(&mut buf, 100, 1001, 1, 5, [1, 2, 3, 4, 5], 0); // a third copy must not bring the slot back
        put(&mut buf, 200, 1002, 1, 7, [0; 5], 0);
        let r = scan(&buf);
        assert!(r.read[0].is_none());
        assert!(r.unread.contains(&(0, UNREAD_COPIES)));
        assert!(r.read[2].is_some(), "the Ring's record is its own");
        assert_eq!(r.unread.len(), 2); // the Weapon (copies) and the Face (not found)
    }

    /// Weapon (100), Bullets (400, object 1004, slot 1) and Ring (200).
    fn worn_with_bullets() -> Vec<i32> {
        let mut w = vec![0; 15];
        w[0] = 100;
        w[1] = 400;
        w[2] = 200;
        w
    }

    fn objects_with_bullets() -> HashMap<(i32, u64), usize> {
        HashMap::from([((100, 1001), 0), ((400, 1004), 1), ((200, 1002), 2)])
    }

    fn scan_with_bullets(buf: &[u8]) -> WornRecords {
        let (w, o) = (worn_with_bullets(), objects_with_bullets());
        let mut s = RecordScan::new(&w, &o);
        s.feed(buf);
        s.finish()
    }

    /// A worn Bullets record as Rubito's client holds it (Bullets (Mind), 1,080 of them): no tarot, soul, mods, sources
    /// (-1) or fusion, no durability. `flags` is the whole word at +12.
    fn put_bullets(buf: &mut Vec<u8>, id: i32, obj: u64, flags: u32) {
        let mut r = [0u8; 64];
        r[0..4].copy_from_slice(&id.to_le_bytes());
        r[4..8].copy_from_slice(&(obj as u32).to_le_bytes());
        r[8..12].copy_from_slice(&((obj >> 32) as u32).to_le_bytes());
        r[12..16].copy_from_slice(&flags.to_le_bytes());
        r[44..48].copy_from_slice(&(-1i32).to_le_bytes());
        r[48..52].copy_from_slice(&(-1i32).to_le_bytes());
        buf.extend_from_slice(&r);
    }

    /// Changes one field of the record written last (`at`: its offset in the record).
    fn patch(buf: &mut [u8], at: usize, bytes: &[u8]) {
        let start = buf.len() - 64 + at;
        buf[start..start + bytes.len()].copy_from_slice(bytes);
    }

    #[test]
    fn a_worn_stack_of_bullets_is_read() {
        // the three copies Rubito's client holds: two with the flag bytes 0x0101, one without
        let mut buf = vec![0u8; 64];
        put_bullets(&mut buf, 400, 1004, 0x0101_0438);
        put_bullets(&mut buf, 400, 1004, 0x0101_0438);
        put_bullets(&mut buf, 400, 1004, 0x0000_0438);
        put(&mut buf, 100, 1001, 0x0101_0001, 5, [1, 2, 3, 4, 5], 41);
        let r = scan_with_bullets(&buf);
        assert_eq!(r.unread, vec![(2, UNREAD_NOT_FOUND)], "only the Ring has no record");
        let b = r.read[1].as_ref().expect("bullets");
        assert_eq!((b.id, b.tarot, b.soul, b.basic, b.special), (400, 0, 0, 0, 0));
        assert_eq!((b.mods.clone(), b.fuse.clone()), (vec![0; 5], vec![0; 3]));
        assert_eq!((b.durability, b.max_durability), (0, 0));
        assert!(r.read[0].is_some(), "the Weapon is read as before");
    }

    #[test]
    fn a_stack_without_the_durability_flag_bytes_is_read_too() {
        let mut buf = vec![0u8; 64];
        put_bullets(&mut buf, 400, 1004, 0x0000_0438);
        let r = scan_with_bullets(&buf);
        assert_eq!(r.read[1].as_ref().map(|b| b.durability), Some(-1));
        assert!(r.unread.iter().all(|u| u.0 != 1));
    }

    #[test]
    fn copies_with_another_count_are_still_one_item() {
        // a stale copy from before some shots: the count is not part of what the copies must agree on
        let mut buf = vec![0u8; 64];
        put_bullets(&mut buf, 400, 1004, 0x0101_0438);
        put_bullets(&mut buf, 400, 1004, 0x0000_0430);
        let r = scan_with_bullets(&buf);
        assert!(r.read[1].is_some());
        assert!(r.unread.iter().all(|u| u.0 != 1));
    }

    #[test]
    fn the_stack_count_has_limits() {
        for (flags, ok) in [
            (0x0000_0001u32, true),
            (0x0101_0001, true),
            (0x0000_0002, true),
            (0x0101_C350, true), // 50,000: the biggest bullets stack in the item data
            (0x0101_C351, false),
            (0x0101_FFFF, false),
            (0x0101_0000, false), // a stack of 0 is no worn item
            (0x0000_0000, false),
        ] {
            let mut buf = vec![0u8; 64];
            put_bullets(&mut buf, 400, 1004, flags);
            let r = scan_with_bullets(&buf);
            assert_eq!(r.read[1].is_some(), ok, "flags {flags:#010X}");
            if !ok {
                assert!(r.unread.contains(&(1, UNREAD_FLAGS)), "flags {flags:#010X}");
            }
        }
    }

    #[test]
    fn other_flag_bytes_are_refused_for_bullets_too() {
        for flags in [0x0001_0438u32, 0x0100_0438, 0x0201_0438, 0x0301_0438, 0xFFFF_0438] {
            let mut buf = vec![0u8; 64];
            put_bullets(&mut buf, 400, 1004, flags);
            let r = scan_with_bullets(&buf);
            assert!(r.read[1].is_none(), "flags {flags:#010X}");
            assert!(r.unread.contains(&(1, UNREAD_FLAGS)));
        }
    }

    #[test]
    fn a_bigger_stack_is_taken_for_the_bullets_slot_only() {
        // every other worn piece is a stack of 1; a record with a bigger stack under its item id and object id is
        // something else
        let mut buf = vec![0u8; 64];
        put(&mut buf, 100, 1001, 0x0000_0438, 5, [1, 2, 3, 4, 5], 0);
        put(&mut buf, 200, 1002, 0x0101_0002, 7, [0; 5], 41);
        let r = scan_with_bullets(&buf);
        assert!(r.read[0].is_none() && r.read[2].is_none());
        assert_eq!(r.unread, vec![(0, UNREAD_FLAGS), (1, UNREAD_NOT_FOUND), (2, UNREAD_FLAGS)]);
    }

    #[test]
    fn a_bullets_stack_needs_the_rest_of_the_record_in_range() {
        // (offset in the record, bytes): the same flags, one field that no bullets record has
        let wrong: [(usize, &[u8]); 8] = [
            (26, &(-5i16).to_le_bytes()),   // negative tarot
            (28, &(-1i16).to_le_bytes()),   // negative soul
            (30, &300u16.to_le_bytes()),    // a mod id past 255
            (38, &1000u16.to_le_bytes()),   // the fifth mod
            (44, &(-7i32).to_le_bytes()),   // basic effect item
            (48, &2_000_000i32.to_le_bytes()), // special effect item
            (52, &[0x80]),                  // fusion bonus -128
            (54, &[0xFF]),                  // fusion bonus -1
        ];
        for (at, bytes) in wrong {
            let mut buf = vec![0u8; 64];
            put_bullets(&mut buf, 400, 1004, 0x0101_0438);
            patch(&mut buf, at, bytes);
            let r = scan_with_bullets(&buf);
            assert!(r.read[1].is_none(), "field at +{at}");
            assert!(r.unread.contains(&(1, UNREAD_FLAGS)), "field at +{at}");
        }
        // a stack of 1 keeps the old rule: only the flags word is looked at
        let mut buf = vec![0u8; 64];
        put_bullets(&mut buf, 400, 1004, 0x0101_0001);
        patch(&mut buf, 26, &(-5i16).to_le_bytes());
        assert!(scan_with_bullets(&buf).read[1].is_some());
    }

    #[test]
    fn the_bullets_slot_without_a_record_is_still_not_found() {
        // another bullets stack (other object id): not the worn one's record
        let mut buf = vec![0u8; 64];
        put_bullets(&mut buf, 400, 5555, 0x0101_0438);
        let r = scan_with_bullets(&buf);
        assert!(r.unread.contains(&(1, UNREAD_NOT_FOUND)));
    }

    #[test]
    fn nothing_read_at_all_is_an_error_not_a_partial_read() {
        let r = scan(&[0u8; 256]);
        assert_eq!(r.unread.len(), 3);
        assert_eq!(accept(r, &worn()), Err("no item record found"));
        let mut buf = vec![0u8; 64];
        put(&mut buf, 100, 1001, 3, 5, [0; 5], 0);
        put(&mut buf, 200, 1002, 3, 5, [0; 5], 0);
        put(&mut buf, 300, 1003, 3, 5, [0; 5], 0);
        assert_eq!(accept(scan(&buf), &worn()), Err("no item record with known flags"));
        // one record is enough to keep the read
        put(&mut buf, 100, 1001, 1, 5, [0; 5], 0);
        let ok = accept(scan(&buf), &worn()).expect("partial");
        assert_eq!(ok.unread.len(), 2);
        // nothing worn: nothing to find, nothing missing
        let none = vec![0; 15];
        let o = HashMap::new();
        let mut s = RecordScan::new(&none, &o);
        s.feed(&[0u8; 128]);
        assert_eq!(accept(s.finish(), &none).map(|r| r.unread.len()), Ok(0));
    }
}

#[cfg(test)]
mod sjis_tests {
    use super::sjis;

    #[test]
    fn sjis_decodes_like_dotnet_932() {
        assert_eq!(sjis(b"Ab"), "Ab");
        assert_eq!(sjis(&[0x82, 0xA0]), "\u{3042}"); // hiragana a
        assert_eq!(sjis(&[0xB1]), "\u{FF71}"); // half-width katakana
        assert_eq!(sjis(&[0x81]), "\u{30FB}"); // lone lead byte
        assert_eq!(sjis(&[0x81, 0x00]), "\u{30FB}"); // invalid trail takes the lead's partner along
        assert_eq!(sjis(&[0xA0, 0x41]), "\u{F8F0}A");
        assert_eq!(sjis(&[0xFD, 0xFF]), "\u{F8F1}\u{F8F3}");
    }
}
