//! rz: a tiny relational search index for your files.
//!
//! One file, standard library only. It indexes names, folders and file text,
//! then links files to their relatives (imports and links, identical copies,
//! versions, companions such as tests and headers, and files edited
//! together). Search uses those links to rank results and to explain them.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const INDEX_FILE: &str = ".rzindex";
const MAGIC: &[u8] = b"RZL3";
const MAX_TEXT: usize = 256 * 1024;
const MAX_REFS: usize = 48;
const DAY_MS: i64 = 86_400_000;
const SKIP_DIRS: &[&str] = &[
    ".git", ".hg", ".svn", "node_modules", "target", "__pycache__", ".venv", "venv", ".tox",
    ".mypy_cache", ".pytest_cache",
];
const BINARY_EXT: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "tif", "tiff", "heic", "psd", "mp3", "wav",
    "flac", "ogg", "m4a", "mp4", "mov", "mkv", "avi", "webm", "zip", "gz", "tgz", "bz2", "xz", "7z",
    "rar", "zst", "pdf", "exe", "dll", "so", "dylib", "a", "o", "obj", "class", "jar", "pyc", "wasm",
    "bin", "dat", "db", "sqlite", "ttf", "otf", "woff", "woff2", "iso", "dmg", "rlib", "rmeta",
];
const REF_EXT: &[&str] = &[
    "rs", "py", "js", "ts", "tsx", "jsx", "mjs", "cjs", "json", "toml", "yaml", "yml", "md", "txt",
    "html", "htm", "css", "scss", "c", "h", "cc", "cpp", "hpp", "go", "java", "kt", "rb", "php",
    "sh", "sql", "csv", "xml", "svg", "png", "jpg", "jpeg", "gif", "pdf", "ini", "cfg", "vue",
    "swift", "lua", "zig",
];
const STOP: &[&str] = &[
    "the", "and", "for", "that", "this", "with", "from", "are", "was", "not", "but", "have", "you",
    "all", "can", "its", "into", "then", "than", "there", "their", "which", "will", "would", "been",
    "has", "had", "our", "out", "any", "also",
];

// ===================================================================== text

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn mtime_of(m: &fs::Metadata) -> i64 {
    m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// `parseHTTPRequest_v2` -> [parse, http, request, v2]
fn split_ident(w: &str) -> Vec<String> {
    let cs: Vec<char> = w.chars().collect();
    let (mut parts, mut cur) = (Vec::new(), String::new());
    for i in 0..cs.len() {
        let c = cs[i];
        if !c.is_alphanumeric() {
            if !cur.is_empty() {
                parts.push(std::mem::take(&mut cur));
            }
            continue;
        }
        if !cur.is_empty() {
            let p = cs[i - 1];
            let next_lower = cs.get(i + 1).is_some_and(|n| n.is_lowercase());
            if (p.is_lowercase() && c.is_uppercase()) || (p.is_uppercase() && c.is_uppercase() && next_lower) {
                parts.push(std::mem::take(&mut cur));
            }
        }
        cur.extend(c.to_lowercase());
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    parts
}

fn keep(t: &str) -> bool {
    let n = t.len();
    let digits = t.bytes().filter(u8::is_ascii_digit).count();
    // drop stopwords, long numbers, and hash/hex-like noise such as "a3f9c0d21e"
    (2..=32).contains(&n) && !STOP.contains(&t) && !(n > 4 && digits == n) && !(n >= 8 && digits >= 3)
}

/// Words are indexed whole and also split into their identifier parts.
fn add_tokens(text: &str, out: &mut HashSet<String>) {
    for w in text.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
        if w.len() < 2 {
            continue;
        }
        let compound = w.contains('_') || (w.chars().skip(1).any(char::is_uppercase) && w.chars().any(char::is_lowercase));
        if compound {
            out.extend(split_ident(w).into_iter().filter(|p| keep(p)));
        }
        let lw = w.to_lowercase();
        if keep(&lw) {
            out.insert(lw);
        }
    }
}

fn tokens_of(s: &str) -> Vec<String> {
    let mut set = HashSet::new();
    add_tokens(s, &mut set);
    let mut v: Vec<String> = set.into_iter().collect();
    v.sort();
    v
}

/// ("Report Final", "md") from "Report Final.MD"
fn split_name(name: &str) -> (&str, String) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], name[i + 1..].to_lowercase()),
        _ => (name, String::new()),
    }
}

fn name_tokens(name: &str) -> Vec<String> {
    let (stem, ext) = split_name(name);
    let mut v = split_ident(stem);
    for extra in [stem.to_lowercase(), ext] {
        if !extra.is_empty() && !v.contains(&extra) {
            v.push(extra);
        }
    }
    v
}

/// "report_v2 (1)" / "report-final" / "report copy" -> "report"
fn version_stem(stem: &str) -> String {
    let mut s = stem.to_lowercase();
    loop {
        let before = s.len();
        if s.ends_with(')') {
            if let Some(i) = s.rfind(" (") {
                let inner = &s[i + 2..s.len() - 1];
                if !inner.is_empty() && (inner.bytes().all(|b| b.is_ascii_digit()) || inner == "copy") {
                    s.truncate(i);
                }
            }
        }
        if let Some(i) = s.rfind(['_', '-', '.', ' ']) {
            let tail = &s[i + 1..];
            let num = |t: &str| !t.is_empty() && t.len() <= 4 && t.bytes().all(|b| b.is_ascii_digit());
            let is_ver = matches!(tail, "final" | "draft" | "old" | "new" | "copy" | "backup" | "bak" | "orig" | "latest" | "edited" | "wip")
                || num(tail)
                || tail.strip_prefix("rev").or_else(|| tail.strip_prefix('v')).is_some_and(num);
            if is_ver && i > 0 {
                s.truncate(i);
            }
        }
        if s.len() == before {
            return s;
        }
    }
}

/// "test_cache" / "cache_test" / "cache.spec" / "Cache.module" -> "cache"
fn companion_core(stem: &str) -> String {
    let s = stem.to_lowercase();
    for p in ["test_", "tests_"] {
        if let Some(t) = s.strip_prefix(p).filter(|t| !t.is_empty()) {
            return t.into();
        }
    }
    for suf in ["_test", "_tests", ".test", ".spec", "_spec", ".stories", ".module", ".d"] {
        if let Some(t) = s.strip_suffix(suf).filter(|t| !t.is_empty()) {
            return t.into();
        }
    }
    s
}

/// Edit distance <= 1, counting a swap of neighbours as one edit.
fn one_edit(a: &str, b: &str) -> bool {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if a == b {
        return true;
    }
    let (la, lb) = (a.len(), b.len());
    if la.abs_diff(lb) > 1 {
        return false;
    }
    let mut i = 0;
    while i < la.min(lb) && a[i] == b[i] {
        i += 1;
    }
    match la.cmp(&lb) {
        std::cmp::Ordering::Equal => {
            a[i + 1..] == b[i + 1..] || (i + 1 < la && a[i] == b[i + 1] && a[i + 1] == b[i] && a[i + 2..] == b[i + 2..])
        }
        std::cmp::Ordering::Greater => a[i + 1..] == b[i..],
        std::cmp::Ordering::Less => a[i..] == b[i + 1..],
    }
}

fn glob(p: &[u8], s: &[u8]) -> bool {
    let (mut pi, mut si, mut star, mut mark) = (0, 0, None, 0);
    while si < s.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            pi += 1;
            mark = si;
        } else if let Some(sp) = star {
            pi = sp + 1;
            mark += 1;
            si = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

fn parent(p: &str) -> &str {
    p.rfind('/').map_or("", |i| &p[..i])
}

/// Join `rel` onto `dir`, resolving `.` and `..`. None if it climbs above the root.
fn join_norm(dir: &str, rel: &str) -> Option<String> {
    let mut parts: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
    for seg in rel.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }
    Some(parts.join("/"))
}

// ===================================================================== walk

struct Rule {
    base: String,
    pat: String,
    anchored: bool,
    dir_only: bool,
    negate: bool,
}

fn read_rules(dir: &Path, base: &str, out: &mut Vec<Rule>) {
    for f in [".gitignore", ".rzignore"] {
        let Ok(txt) = fs::read_to_string(dir.join(f)) else { continue };
        for line in txt.lines() {
            let l = line.trim();
            if l.is_empty() || l.starts_with('#') {
                continue;
            }
            let (negate, l) = match l.strip_prefix('!') {
                Some(r) => (true, r),
                None => (false, l),
            };
            let dir_only = l.ends_with('/');
            let l = l.trim_end_matches('/');
            let pat = l.trim_start_matches('/').to_string();
            if !pat.is_empty() {
                out.push(Rule { base: base.to_string(), anchored: l.contains('/'), pat, dir_only, negate });
            }
        }
    }
}

fn ignored(rules: &[Rule], rel: &str, name: &str, is_dir: bool) -> bool {
    let mut ig = false;
    for r in rules.iter().filter(|r| is_dir || !r.dir_only) {
        let hit = if r.anchored {
            let sub = if r.base.is_empty() { Some(rel) } else { rel.strip_prefix(r.base.as_str()).and_then(|s| s.strip_prefix('/')) };
            sub.is_some_and(|s| glob(r.pat.as_bytes(), s.as_bytes()))
        } else {
            glob(r.pat.as_bytes(), name.as_bytes())
        };
        if hit {
            ig = !r.negate;
        }
    }
    ig
}

struct Walked {
    rel: String,
    size: u64,
    mtime: i64,
}

#[derive(Clone, Copy, Default)]
struct WalkOpts {
    hidden: bool,
    no_ignore: bool,
}

fn walk(root: &Path, o: WalkOpts) -> Vec<Walked> {
    let mut out = Vec::new();
    walk_dir(root, "", o, &mut Vec::new(), &mut out);
    out
}

fn walk_dir(abs: &Path, rel: &str, o: WalkOpts, rules: &mut Vec<Rule>, out: &mut Vec<Walked>) {
    let n = rules.len();
    if !o.no_ignore {
        read_rules(abs, rel, rules);
    }
    if let Ok(rd) = fs::read_dir(abs) {
        let mut ents: Vec<_> = rd.flatten().collect();
        ents.sort_by_key(|e| e.file_name());
        for e in ents {
            let Some(name) = e.file_name().to_str().map(String::from) else { continue };
            if name.starts_with(INDEX_FILE) || name.contains(['\t', '\n']) || (!o.hidden && name.starts_with('.')) {
                continue;
            }
            let Ok(ft) = e.file_type() else { continue };
            let child = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            if ft.is_dir() {
                if !o.no_ignore && (SKIP_DIRS.contains(&name.as_str()) || ignored(rules, &child, &name, true)) {
                    continue;
                }
                walk_dir(&e.path(), &child, o, rules, out);
            } else if ft.is_file() {
                if !o.no_ignore && ignored(rules, &child, &name, false) {
                    continue;
                }
                if let Ok(m) = e.metadata() {
                    out.push(Walked { rel: child, size: m.len(), mtime: mtime_of(&m) });
                }
            } // symlinks are never followed
        }
    }
    rules.truncate(n);
}

// ================================================================== extract

struct Extracted {
    terms: Vec<String>,
    refs: Vec<String>,
}

fn read_text(abs: &Path) -> Option<String> {
    let mut buf = Vec::new();
    fs::File::open(abs).ok()?.take(MAX_TEXT as u64).read_to_end(&mut buf).ok()?;
    if buf[..buf.len().min(8192)].contains(&0) {
        return None;
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn extract(abs: &Path, ext: &str) -> Extracted {
    if BINARY_EXT.contains(&ext) {
        return Extracted { terms: vec![], refs: vec![] };
    }
    match read_text(abs) {
        Some(t) => Extracted { terms: tokens_of(&t), refs: extract_refs(&t, ext) },
        None => Extracted { terms: vec![], refs: vec![] },
    }
}

fn push_ref(out: &mut Vec<String>, s: String) {
    if out.len() < MAX_REFS && !s.is_empty() && !out.contains(&s) {
        out.push(s);
    }
}

/// Things a file points at. A leading `~` means "look in this folder, then each parent".
fn extract_refs(text: &str, ext: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines().take(4000) {
        let l = line.trim();
        match ext {
            "rs" => {
                let l = l.strip_prefix("pub ").unwrap_or(l);
                if let Some(m) = l.strip_prefix("mod ").and_then(|r| r.strip_suffix(';')) {
                    push_ref(&mut out, format!("~{}.rs", m.trim()));
                    push_ref(&mut out, format!("~{}/mod.rs", m.trim()));
                } else if let Some(r) = l.strip_prefix("use crate::").or_else(|| l.strip_prefix("use super::")) {
                    let m: String = r.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
                    if !m.is_empty() {
                        push_ref(&mut out, format!("~{m}.rs"));
                        push_ref(&mut out, format!("~{m}/mod.rs"));
                    }
                }
            }
            "py" => {
                let module = if let Some(r) = l.strip_prefix("from ") {
                    r.split_whitespace().next()
                } else {
                    l.strip_prefix("import ").and_then(|r| r.split([',', ' ']).next())
                };
                if let Some(m) = module.map(|m| m.trim_start_matches('.')).filter(|m| !m.is_empty()) {
                    let p = m.replace('.', "/");
                    push_ref(&mut out, format!("~{p}.py"));
                    push_ref(&mut out, format!("~{p}/__init__.py"));
                }
            }
            _ => {}
        }
        for raw in l.split(|c: char| c.is_whitespace() || "\"'`()<>[]{},;=|".contains(c)) {
            let t = raw.trim_end_matches(['.', ':', '!', '?', '#']);
            if t.len() < 3 || t.contains("://") || t.starts_with('-') || !t.chars().all(|c| c.is_alphanumeric() || "_./-@".contains(c)) {
                continue;
            }
            if t.starts_with("./") || t.starts_with("../") {
                push_ref(&mut out, t.to_string());
                continue;
            }
            let name = t.rsplit('/').next().unwrap_or(t);
            let (stem, e) = split_name(name);
            if stem.len() >= 2 && REF_EXT.contains(&e.as_str()) && !stem.contains('@') {
                push_ref(&mut out, t.trim_start_matches('/').to_string());
            }
        }
    }
    out
}

fn hash_file(abs: &Path, size: u64) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ size;
    let mut mix = |bytes: &[u8]| {
        for c in bytes.chunks(8) {
            let mut w = [0u8; 8];
            w[..c.len()].copy_from_slice(c);
            h = (h.rotate_left(5) ^ u64::from_le_bytes(w)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    };
    let Ok(mut f) = fs::File::open(abs) else { return 0 };
    let mut buf = vec![0u8; 1 << 16];
    let mut read_some = |f: &mut fs::File, limit: u64, mix: &mut dyn FnMut(&[u8])| {
        let mut left = limit;
        while left > 0 {
            let want = (buf.len() as u64).min(left) as usize;
            match f.read(&mut buf[..want]) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    mix(&buf[..n]);
                    left -= n as u64;
                }
            }
        }
    };
    if size <= 16 << 20 {
        read_some(&mut f, size, &mut mix);
    } else {
        // big files: head and tail are enough to tell copies apart in practice
        use std::io::{Seek, SeekFrom};
        read_some(&mut f, 1 << 20, &mut mix);
        if f.seek(SeekFrom::End(-(1 << 20))).is_ok() {
            read_some(&mut f, 1 << 20, &mut mix);
        }
    }
    h | 1 // 0 means "not hashed"
}

fn par_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let threads = std::thread::available_parallelism().map_or(2, |n| n.get()).min(16);
    let next = AtomicUsize::new(0);
    let out: Vec<Mutex<Option<R>>> = items.iter().map(|_| Mutex::new(None)).collect();
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= items.len() {
                    break;
                }
                let r = f(&items[i]);
                *out[i].lock().unwrap() = Some(r);
            });
        }
    });
    out.into_iter().map(|m| m.into_inner().unwrap().unwrap()).collect()
}

// ==================================================================== index

struct FileRec {
    path: String,
    size: u64,
    mtime: i64,
    hash: u64,
    terms: Vec<u32>, // ids into Index::dict, ascending
    refs: Vec<String>,
}

struct Index {
    root: String,
    dict: Dict,
    files: Vec<FileRec>,
    links: Vec<(u32, u32, Rel)>, // file a -> file b, computed at index time
}

/// Sorted words packed into one string, so lookups and prefix scans are binary searches
/// and loading a million words is a single allocation.
#[derive(Default)]
struct Dict {
    blob: String,
    off: Vec<u32>, // word i = blob[off[i]..off[i+1]]
}

impl Dict {
    fn len(&self) -> usize {
        self.off.len().saturating_sub(1)
    }
    fn get(&self, i: usize) -> &str {
        &self.blob[self.off[i] as usize..self.off[i + 1] as usize]
    }
    fn lower_bound(&self, s: &str) -> usize {
        let (mut lo, mut hi) = (0, self.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.get(mid) < s { lo = mid + 1 } else { hi = mid }
        }
        lo
    }
    fn find(&self, s: &str) -> Option<u32> {
        let i = self.lower_bound(s);
        (i < self.len() && self.get(i) == s).then_some(i as u32)
    }
    fn push(&mut self, s: &str) {
        if self.off.is_empty() {
            self.off.push(0);
        }
        self.blob.push_str(s);
        self.off.push(self.blob.len() as u32);
    }
}

#[derive(Default)]
struct Report {
    files: usize,
    new: usize,
    changed: usize,
    removed: usize,
    reused: usize,
    ms: u128,
}

fn build(root: &Path, old: Option<Index>, o: WalkOpts) -> io::Result<(Index, Report)> {
    let t0 = Instant::now();
    let root = fs::canonicalize(root)?;
    let walked = walk(&root, o);
    let mut rep = Report { files: walked.len(), ..Default::default() };

    let mut dict: Vec<String> = Vec::new();
    let mut ids: HashMap<String, u32> = HashMap::new();
    let mut intern = |s: String, dict: &mut Vec<String>| -> u32 {
        *ids.entry(s).or_insert_with_key(|k| {
            dict.push(k.clone());
            dict.len() as u32 - 1
        })
    };

    let (old_dict, mut old_files) = match old {
        Some(ix) if ix.root == root.to_string_lossy() => {
            (ix.dict, ix.files.into_iter().map(|f| (f.path.clone(), f)).collect::<HashMap<_, _>>())
        }
        _ => (Dict::default(), HashMap::new()),
    };

    let mut files = Vec::with_capacity(walked.len());
    let mut todo = Vec::new();
    for w in walked {
        match old_files.remove(&w.rel) {
            Some(f) if f.size == w.size && f.mtime == w.mtime => {
                rep.reused += 1;
                let terms = f.terms.iter().map(|&t| intern(old_dict.get(t as usize).to_string(), &mut dict)).collect();
                files.push(FileRec { terms, ..f });
            }
            prev => {
                if prev.is_some() { rep.changed += 1 } else { rep.new += 1 }
                todo.push(files.len());
                files.push(FileRec { path: w.rel, size: w.size, mtime: w.mtime, hash: 0, terms: vec![], refs: vec![] });
            }
        }
    }
    rep.removed = old_files.len();
    drop(old_files);

    for chunk in todo.chunks(4096) {
        let got = par_map(chunk, |&i| {
            let p = &files[i].path;
            extract(&root.join(p), &split_name(p.rsplit('/').next().unwrap()).1)
        });
        for (&i, ex) in chunk.iter().zip(got) {
            files[i].terms = ex.terms.into_iter().map(|t| intern(t, &mut dict)).collect();
            files[i].refs = ex.refs;
        }
    }

    // Only files that share a size with another file can be copies, so only they get hashed.
    let mut sizes: HashMap<u64, u32> = HashMap::new();
    for f in &files {
        *sizes.entry(f.size).or_default() += 1;
    }
    let need: Vec<usize> = (0..files.len()).filter(|&i| files[i].size > 0 && files[i].hash == 0 && sizes[&files[i].size] > 1).collect();
    let hashes = par_map(&need, |&i| hash_file(&root.join(&files[i].path), files[i].size));
    for (&i, h) in need.iter().zip(hashes) {
        files[i].hash = h;
    }

    // Sort the dictionary and renumber terms to match.
    let mut order: Vec<u32> = (0..dict.len() as u32).collect();
    order.sort_unstable_by(|&a, &b| dict[a as usize].cmp(&dict[b as usize]));
    let mut remap = vec![0u32; dict.len()];
    for (new, &old) in order.iter().enumerate() {
        remap[old as usize] = new as u32;
    }
    let mut taken: Vec<Option<String>> = dict.into_iter().map(Some).collect();
    let mut dict = Dict::default();
    for &o in &order {
        dict.push(&taken[o as usize].take().unwrap());
    }
    drop(taken);
    for f in &mut files {
        f.terms.iter_mut().for_each(|t| *t = remap[*t as usize]);
        f.terms.sort_unstable();
    }

    let links = compute_links(&files);
    rep.ms = t0.elapsed().as_millis();
    Ok((Index { root: root.to_string_lossy().into_owned(), dict, files, links }, rep))
}

// ==================================================================== store
//
// Binary, little and simple: "RZL3", then varints. The sorted dictionary is
// front-coded (each word stores only what differs from the previous one) and
// each file's term ids are delta-coded.

fn put(w: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        w.push(v as u8 | 0x80);
        v >>= 7;
    }
    w.push(v as u8);
}

fn put_str(w: &mut Vec<u8>, s: &str) {
    put(w, s.len() as u64);
    w.extend_from_slice(s.as_bytes());
}

fn save(ix: &Index, path: &Path) -> io::Result<()> {
    let mut w = Vec::with_capacity(1 << 20);
    w.extend_from_slice(MAGIC);
    put_str(&mut w, &ix.root);
    put(&mut w, ix.dict.len() as u64);
    let mut prev = "";
    for t in (0..ix.dict.len()).map(|i| ix.dict.get(i)) {
        let shared = prev.bytes().zip(t.bytes()).take_while(|(a, b)| a == b).count();
        let shared = (0..=shared).rev().find(|&i| t.is_char_boundary(i)).unwrap_or(0);
        put(&mut w, shared as u64);
        put_str(&mut w, &t[shared..]);
        prev = t;
    }
    put(&mut w, ix.files.len() as u64);
    for f in &ix.files {
        put_str(&mut w, &f.path);
        put(&mut w, f.size);
        put(&mut w, f.mtime.max(0) as u64);
        w.extend_from_slice(&f.hash.to_le_bytes());
        put(&mut w, f.terms.len() as u64);
        let mut last = 0;
        for &t in &f.terms {
            put(&mut w, (t - last) as u64);
            last = t;
        }
        put(&mut w, f.refs.len() as u64);
        for r in &f.refs {
            put_str(&mut w, r);
        }
    }
    put(&mut w, ix.links.len() as u64);
    let mut last = 0;
    for &(a, b, r) in &ix.links {
        put(&mut w, (a - last) as u64); // links are sorted by a
        put(&mut w, b as u64);
        w.push(r as u8);
        last = a;
    }
    let tmp = PathBuf::from(format!("{}.tmp", path.display()));
    fs::write(&tmp, &w)?;
    fs::rename(tmp, path)
}

struct Reader<'a> {
    b: &'a [u8],
    i: usize,
}

impl Reader<'_> {
    fn err(m: &str) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, format!("corrupt index ({m}); run `rz index` again"))
    }
    fn num(&mut self) -> io::Result<u64> {
        let (mut v, mut shift) = (0u64, 0);
        loop {
            let byte = *self.b.get(self.i).ok_or_else(|| Self::err("truncated"))?;
            self.i += 1;
            if shift > 63 {
                return Err(Self::err("bad number"));
            }
            v |= ((byte & 0x7f) as u64) << shift;
            if byte < 0x80 {
                return Ok(v);
            }
            shift += 7;
        }
    }
    fn bytes(&mut self, n: usize) -> io::Result<&[u8]> {
        let end = self.i.checked_add(n).filter(|&e| e <= self.b.len()).ok_or_else(|| Self::err("truncated"))?;
        let s = &self.b[self.i..end];
        self.i = end;
        Ok(s)
    }
    fn str(&mut self) -> io::Result<String> {
        let n = self.num()? as usize;
        String::from_utf8(self.bytes(n)?.to_vec()).map_err(|_| Self::err("bad text"))
    }
    fn count(&mut self) -> io::Result<usize> {
        let n = self.num()? as usize;
        if n > self.b.len() {
            return Err(Self::err("bad count")); // every item takes at least one byte
        }
        Ok(n)
    }
}

fn load(path: &Path) -> io::Result<Index> {
    let data = fs::read(path)?;
    if !data.starts_with(MAGIC) {
        return Err(Reader::err("not an rz index"));
    }
    let mut r = Reader { b: &data, i: MAGIC.len() };
    let root = r.str()?;
    let nd = r.count()?;
    let mut dict = Dict { blob: String::with_capacity(nd * 8), off: Vec::with_capacity(nd + 1) };
    dict.off.push(0);
    for _ in 0..nd {
        let shared = r.num()? as usize;
        let start = *dict.off.last().unwrap() as usize;
        let prev_start = if dict.off.len() >= 2 { dict.off[dict.off.len() - 2] as usize } else { start };
        if shared > start - prev_start || !dict.blob.is_char_boundary(prev_start + shared) {
            return Err(Reader::err("dictionary"));
        }
        dict.blob.extend_from_within(prev_start..prev_start + shared);
        let n = r.num()? as usize;
        let tail = std::str::from_utf8(r.bytes(n)?).map_err(|_| Reader::err("bad text"))?;
        dict.blob.push_str(tail);
        dict.off.push(dict.blob.len() as u32);
    }
    let nf = r.count()?;
    let mut files = Vec::with_capacity(nf);
    for _ in 0..nf {
        let path = r.str()?;
        let size = r.num()?;
        let mtime = r.num()? as i64;
        let hash = u64::from_le_bytes(r.bytes(8)?.try_into().unwrap());
        let nt = r.count()?;
        let mut terms = Vec::with_capacity(nt);
        let mut acc = 0u64;
        for _ in 0..nt {
            acc += r.num()?;
            if acc >= nd as u64 {
                return Err(Reader::err("term id"));
            }
            terms.push(acc as u32);
        }
        let nr = r.count()?;
        let refs = (0..nr).map(|_| r.str()).collect::<io::Result<Vec<_>>>()?;
        files.push(FileRec { path, size, mtime, hash, terms, refs });
    }
    let nl = r.count()?;
    let mut links = Vec::with_capacity(nl);
    let mut a = 0u64;
    for _ in 0..nl {
        a += r.num()?;
        let b = r.num()?;
        let k = r.bytes(1)?[0];
        if a >= nf as u64 || b >= nf as u64 || k as usize >= Rel::ALL.len() {
            return Err(Reader::err("link"));
        }
        links.push((a as u32, b as u32, Rel::ALL[k as usize]));
    }
    Ok(Index { root, dict, files, links })
}

// ==================================================================== graph

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
enum Rel {
    Refs,
    RefBy,
    Dup,
    Version,
    Companion,
    Together,
    Sibling,
}

impl Rel {
    const ALL: [Rel; 7] = [Rel::Refs, Rel::RefBy, Rel::Dup, Rel::Version, Rel::Companion, Rel::Together, Rel::Sibling];
    fn label(self) -> &'static str {
        match self {
            Rel::Refs => "references",
            Rel::RefBy => "referenced by",
            Rel::Dup => "identical to",
            Rel::Version => "other version of",
            Rel::Companion => "companion of",
            Rel::Together => "edited together with",
            Rel::Sibling => "similar name nearby",
        }
    }
    fn weight(self) -> f64 {
        match self {
            Rel::Refs | Rel::Dup => 1.0,
            Rel::RefBy => 0.9,
            Rel::Version => 0.85,
            Rel::Companion => 0.8,
            Rel::Together => 0.5,
            Rel::Sibling => 0.3,
        }
    }
    fn inverse(self) -> Rel {
        match self {
            Rel::Refs => Rel::RefBy,
            Rel::RefBy => Rel::Refs,
            r => r,
        }
    }
}

struct Entry {
    path: String,
    path_lc: String,
    name_lc: String,
    toks: Vec<String>,
    is_dir: bool,
    size: u64,
    mtime: i64,
    depth: usize,
}

impl Entry {
    fn new(path: &str, is_dir: bool, size: u64, mtime: i64) -> Entry {
        let name = path.rsplit('/').next().unwrap_or(path);
        Entry {
            path: path.to_string(),
            path_lc: path.to_lowercase(),
            name_lc: name.to_lowercase(),
            toks: name_tokens(name),
            is_dir,
            size,
            mtime,
            depth: path.matches('/').count(),
        }
    }
}

/// Work out how files relate. Runs once at index time; the result is stored in the index.
fn compute_links(files: &[FileRec]) -> Vec<(u32, u32, Rel)> {
    let mut out: Vec<(u32, u32, Rel)> = Vec::new();
    let clique = |out: &mut Vec<(u32, u32, Rel)>, g: &[u32], r: Rel| {
        for i in 0..g.len() {
            for j in i + 1..g.len() {
                out.push((g[i], g[j], r));
            }
        }
    };

    // references, resolved against real paths
    let by_path: HashMap<&str, u32> = files.iter().enumerate().map(|(i, f)| (f.path.as_str(), i as u32)).collect();
    let mut by_name: HashMap<&str, Vec<u32>> = HashMap::new();
    for (i, f) in files.iter().enumerate() {
        by_name.entry(f.path.rsplit('/').next().unwrap()).or_default().push(i as u32);
    }
    let find = |p: &str| -> Option<u32> {
        const TRY: [&str; 9] = ["", ".ts", ".tsx", ".js", ".jsx", ".mjs", "/index.ts", "/index.js", ".py"];
        let mut buf = String::with_capacity(p.len() + 10);
        TRY.iter().find_map(|s| {
            buf.clear();
            buf.push_str(p);
            buf.push_str(s);
            by_path.get(buf.as_str()).copied()
        })
    };
    for (i, f) in files.iter().enumerate() {
        let dir = parent(&f.path);
        for r in &f.refs {
            let hit = if let Some(rest) = r.strip_prefix('~') {
                let mut d = dir;
                loop {
                    if let Some(id) = join_norm(d, rest).and_then(|p| find(&p)) {
                        break Some(id);
                    }
                    if d.is_empty() {
                        break None;
                    }
                    d = parent(d);
                }
            } else {
                join_norm(dir, r).and_then(|p| find(&p)).or_else(|| join_norm("", r).and_then(|p| find(&p))).or_else(|| {
                    let base = r.rsplit('/').next().unwrap_or(r);
                    match by_name.get(base).map(|v| v.as_slice()) {
                        Some(&[only]) if base.contains('.') => Some(only),
                        _ => None,
                    }
                })
            };
            if let Some(j) = hit.filter(|&j| j != i as u32) {
                out.push((i as u32, j, Rel::Refs));
            }
        }
    }

    // identical copies, versions, companions
    let mut dups: HashMap<(u64, u64), Vec<u32>> = HashMap::new();
    let mut versions: HashMap<(&str, String, String), Vec<u32>> = HashMap::new();
    let mut comps: HashMap<(&str, String), Vec<u32>> = HashMap::new();
    for (i, f) in files.iter().enumerate() {
        if f.hash != 0 {
            dups.entry((f.size, f.hash)).or_default().push(i as u32);
        }
        let (stem, ext) = split_name(f.path.rsplit('/').next().unwrap());
        let dir = parent(&f.path);
        versions.entry((dir, version_stem(stem), ext)).or_default().push(i as u32);
        comps.entry((dir, companion_core(stem))).or_default().push(i as u32);
    }
    for g in dups.values().filter(|g| g.len() > 1) {
        if g.len() <= 16 {
            clique(&mut out, g, Rel::Dup);
        } else {
            g[1..].iter().for_each(|&b| out.push((g[0], b, Rel::Dup)));
        }
    }
    for ((_, stem, _), g) in &versions {
        if (2..=12).contains(&g.len()) && !stem.is_empty() {
            clique(&mut out, g, Rel::Version);
        }
    }
    for g in comps.values().filter(|g| (2..=8).contains(&g.len())) {
        clique(&mut out, g, Rel::Companion);
    }

    // edited together: small bursts of saves within a minute of each other
    let mut by_time: Vec<u32> = (0..files.len() as u32).filter(|&i| files[i as usize].mtime > 0).collect();
    by_time.sort_by_key(|&i| files[i as usize].mtime);
    let mut start = 0;
    for i in 1..=by_time.len() {
        if i == by_time.len() || files[by_time[i] as usize].mtime - files[by_time[i - 1] as usize].mtime > 60_000 {
            if (2..=6).contains(&(i - start)) {
                clique(&mut out, &by_time[start..i], Rel::Together);
            }
            start = i;
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// The loaded index plus everything derived from it. Entry ids: files first, then folders.
struct Db {
    ix: Index,
    entries: Vec<Entry>,
    by_path: HashMap<String, u32>,
    post_off: Vec<u32>, // postings in CSR form: term t -> post[post_off[t]..post_off[t+1]]
    post: Vec<u32>,
    edges: Vec<Vec<(u32, Rel)>>,
    dup_key: HashMap<(u64, u64), u32>, // (size, hash) -> number of copies
}

impl Db {
    fn new(ix: Index) -> Db {
        let nf = ix.files.len();
        let mut entries: Vec<Entry> = ix.files.iter().map(|f| Entry::new(&f.path, false, f.size, f.mtime)).collect();
        let mut dirs: HashMap<String, u32> = HashMap::new();
        for f in &ix.files {
            let mut p = f.path.as_str();
            while let Some(k) = p.rfind('/') {
                p = &p[..k];
                let id = *dirs.entry(p.to_string()).or_insert_with(|| {
                    entries.push(Entry::new(p, true, 0, 0));
                    entries.len() as u32 - 1
                });
                let e = &mut entries[id as usize];
                e.size += f.size;
                e.mtime = e.mtime.max(f.mtime);
            }
        }
        let by_path = entries.iter().enumerate().map(|(i, e)| (e.path.clone(), i as u32)).collect();

        let mut post_off = vec![0u32; ix.dict.len() + 1];
        for f in &ix.files {
            for &t in &f.terms {
                post_off[t as usize + 1] += 1;
            }
        }
        for i in 1..post_off.len() {
            post_off[i] += post_off[i - 1];
        }
        let mut fill = post_off.clone();
        let mut post = vec![0u32; *post_off.last().unwrap() as usize];
        for (id, f) in ix.files.iter().enumerate() {
            for &t in &f.terms {
                post[fill[t as usize] as usize] = id as u32;
                fill[t as usize] += 1;
            }
        }

        let mut edges: Vec<Vec<(u32, Rel)>> = vec![Vec::new(); entries.len()];
        for &(a, b, r) in &ix.links {
            edges[a as usize].push((b, r));
            edges[b as usize].push((a, r.inverse()));
        }
        let mut dup_key: HashMap<(u64, u64), u32> = HashMap::new();
        for f in ix.files.iter().filter(|f| f.hash != 0) {
            *dup_key.entry((f.size, f.hash)).or_default() += 1;
        }
        let _ = nf;
        Db { ix, entries, by_path, post_off, post, edges, dup_key }
    }

    fn term(&self, s: &str) -> Option<u32> {
        self.ix.dict.find(s)
    }

    fn postings(&self, t: u32) -> &[u32] {
        &self.post[self.post_off[t as usize] as usize..self.post_off[t as usize + 1] as usize]
    }

    fn resolve(&self, p: &str) -> Option<u32> {
        let p = p.trim_start_matches("./").trim_end_matches('/');
        if let Some(&id) = self.by_path.get(p) {
            return Some(id);
        }
        let abs = Path::new(p);
        if abs.is_absolute() {
            if let Ok(rel) = abs.strip_prefix(&self.ix.root) {
                return self.by_path.get(rel.to_string_lossy().as_ref()).copied();
            }
        }
        let suffix = format!("/{p}");
        let mut it = self.entries.iter().enumerate().filter(|(_, e)| e.path.ends_with(&suffix));
        match (it.next(), it.next()) {
            (Some((id, _)), None) => Some(id as u32),
            _ => None,
        }
    }

    fn is_dup(&self, id: u32) -> bool {
        self.ix.files.get(id as usize).is_some_and(|f| self.dup_key.get(&(f.size, f.hash)).is_some_and(|&n| n > 1))
    }

    /// Direct relatives, similar names in the same folder, and second-hand references.
    fn related(&self, id: u32, limit: usize) -> Vec<(u32, Rel, f64, Option<u32>)> {
        let mut best: HashMap<u32, (Rel, f64, Option<u32>)> = HashMap::new();
        let offer = |best: &mut HashMap<u32, (Rel, f64, Option<u32>)>, n: u32, r: Rel, w: f64, via: Option<u32>| {
            if n != id && best.get(&n).is_none_or(|b| b.1 < w) {
                best.insert(n, (r, w, via));
            }
        };
        for &(n, r) in &self.edges[id as usize] {
            offer(&mut best, n, r, r.weight(), None);
        }
        let me = &self.entries[id as usize];
        let my_toks: Vec<&String> = me.toks.iter().filter(|t| t.len() >= 3 && !me.name_lc.ends_with(&format!(".{t}"))).collect();
        let dir = parent(&me.path);
        let mut sib = 0;
        for (i, e) in self.entries.iter().enumerate() {
            if sib >= 6 || e.is_dir != me.is_dir || parent(&e.path) != dir {
                continue;
            }
            if e.toks.iter().any(|t| my_toks.contains(&t)) {
                offer(&mut best, i as u32, Rel::Sibling, Rel::Sibling.weight(), None);
                sib += 1;
            }
        }
        for &(n, r) in &self.edges[id as usize] {
            if matches!(r, Rel::Refs | Rel::RefBy | Rel::Companion) {
                for &(m, r2) in self.edges[n as usize].iter().filter(|(_, r2)| matches!(r2, Rel::Refs | Rel::RefBy)).take(20) {
                    offer(&mut best, m, r2, 0.35 * r.weight() * r2.weight(), Some(n));
                }
            }
        }
        let mut v: Vec<_> = best.into_iter().map(|(n, (r, w, via))| (n, r, w, via)).collect();
        v.sort_by(|a, b| b.2.total_cmp(&a.2).then(self.entries[a.0 as usize].path.cmp(&self.entries[b.0 as usize].path)));
        v.truncate(limit);
        v
    }
}

// ==================================================================== query

#[derive(Default, Debug)]
struct Query {
    terms: Vec<String>,
    name_terms: Vec<String>,
    content_terms: Vec<String>,
    phrases: Vec<String>,
    neg: Vec<String>,
    exts: Vec<String>,
    ins: Vec<String>,
    size: Option<(u64, u64)>,
    modified: Option<(i64, i64)>,
    is: Option<String>,
    related: Option<String>,
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

fn split_op(v: &str) -> (Option<char>, &str) {
    match v.chars().next() {
        Some(c @ ('<' | '>')) => (Some(c), v[1..].trim_start_matches('=')),
        _ => (None, v.trim_start_matches('=')),
    }
}

fn parse_size(v: &str) -> Option<(u64, u64)> {
    let (op, rest) = split_op(v);
    let r = rest.to_lowercase();
    let i = r.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(r.len());
    let n: f64 = r[..i].parse().ok()?;
    let mult = match r[i..].trim_end_matches("ib").trim_end_matches('b') {
        "" => 1.0,
        "k" => 1024.0,
        "m" => 1048576.0,
        "g" => 1073741824.0,
        _ => return None,
    };
    let b = (n * mult) as u64;
    Some(match op {
        Some('>') => (b + 1, u64::MAX),
        Some('<') => (0, b.saturating_sub(1)),
        _ => (b - b / 10, b + b / 10),
    })
}

/// modified:<7d (within 7 days), modified:>30d (older), modified:>2024-06-01 (after), modified:2024-06-01 (that day)
fn parse_modified(v: &str, now: i64) -> Option<(i64, i64)> {
    if v == "today" {
        return Some((now - DAY_MS, i64::MAX));
    }
    let (op, rest) = split_op(v);
    let p: Vec<&str> = rest.split('-').collect();
    if p.len() == 3 {
        let (y, m, d): (i64, i64, i64) = (p[0].parse().ok()?, p[1].parse().ok()?, p[2].parse().ok()?);
        if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
            return None;
        }
        let t = days_from_civil(y, m, d) * DAY_MS;
        return Some(match op {
            Some('>') => (t + DAY_MS, i64::MAX),
            Some('<') => (i64::MIN, t),
            _ => (t, t + DAY_MS),
        });
    }
    let i = rest.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(rest.len());
    let n: f64 = rest[..i].parse().ok()?;
    let unit = match &rest[i..] {
        "s" => 1e3,
        "m" | "min" => 6e4,
        "h" => 3.6e6,
        "" | "d" => 8.64e7,
        "w" => 6.048e8,
        "mo" => 2.592e9,
        "y" => 3.1536e10,
        _ => return None,
    };
    let cut = now - (n * unit) as i64;
    Some(if op == Some('>') { (i64::MIN, cut) } else { (cut, i64::MAX) })
}

impl Query {
    fn parse(s: &str, now: i64) -> Query {
        let mut q = Query::default();
        let (mut toks, mut cur, mut quoted) = (Vec::new(), String::new(), false);
        for c in s.chars() {
            if c == '"' {
                if quoted {
                    toks.push(format!("\"{cur}"));
                    cur.clear();
                } else if !cur.is_empty() {
                    toks.push(std::mem::take(&mut cur));
                }
                quoted = !quoted;
            } else if c.is_whitespace() && !quoted {
                if !cur.is_empty() {
                    toks.push(std::mem::take(&mut cur));
                }
            } else {
                cur.push(c);
            }
        }
        if !cur.is_empty() {
            toks.push(if quoted { format!("\"{cur}") } else { cur });
        }
        for t in toks {
            if let Some(p) = t.strip_prefix('"') {
                let p = p.trim().to_lowercase();
                if !p.is_empty() {
                    q.phrases.push(p);
                }
                continue;
            }
            if let Some(n) = t.strip_prefix('-').filter(|n| !n.is_empty()) {
                q.neg.push(n.to_lowercase());
                continue;
            }
            if let Some((k, v)) = t.split_once(':').filter(|(_, v)| !v.is_empty() && !v.starts_with("//")) {
                let handled = match k.to_lowercase().as_str() {
                    "ext" => {
                        q.exts.extend(v.split(',').map(|e| e.trim_start_matches('.').to_lowercase()));
                        true
                    }
                    "in" | "path" => {
                        q.ins.push(v.trim_matches('/').to_lowercase());
                        true
                    }
                    "name" => {
                        q.name_terms.push(v.to_lowercase());
                        true
                    }
                    "content" | "text" => {
                        q.content_terms.push(v.to_lowercase());
                        true
                    }
                    "size" => parse_size(v).map(|r| q.size = Some(r)).is_some(),
                    "modified" | "mod" => parse_modified(v, now).map(|r| q.modified = Some(r)).is_some(),
                    "is" | "type" => {
                        q.is = Some(v.to_lowercase());
                        true
                    }
                    "related" | "rel" => {
                        q.related = Some(v.to_string());
                        true
                    }
                    _ => false,
                };
                if handled {
                    continue;
                }
            }
            let l = t.to_lowercase();
            if l.contains('/') && !l.contains("://") {
                q.ins.push(l.trim_matches('/').to_string());
            } else {
                q.terms.push(l);
            }
        }
        q
    }

    fn has_filters(&self) -> bool {
        !self.exts.is_empty() || !self.ins.is_empty() || self.size.is_some() || self.modified.is_some() || self.is.is_some()
    }

    fn words(&self) -> Vec<String> {
        let mut w: Vec<String> = self.terms.iter().chain(&self.content_terms).cloned().collect();
        for p in &self.phrases {
            w.push(p.clone());
        }
        w
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Any,
    Name,
    Content,
}

struct Hit {
    id: u32,
    score: f64,
    why: Vec<String>,
    via: Vec<(Rel, u32)>,
    dups: usize,
    snippets: Vec<(usize, String)>,
    extra: Vec<String>, // words matched by prefix or typo, used for snippets
}

#[derive(Default)]
struct Acc {
    score: f64,
    matched: usize,
    name: Vec<String>,
    folder: Vec<String>,
    text: usize,
    alt: Vec<(String, String)>, // (query term, the indexed word it matched instead)
}

fn quoted(v: &[String]) -> String {
    v.iter().map(|s| format!("“{s}”")).collect::<Vec<_>>().join(" ")
}

impl Db {
    fn name_score(&self, t: &str, e: &Entry) -> f64 {
        let stem = split_name(&e.name_lc).0;
        if e.name_lc == t || stem == t {
            10.0
        } else if e.toks.iter().any(|k| k == t) {
            7.0
        } else if t.len() >= 2 && e.toks.iter().any(|k| k.starts_with(t)) {
            5.0
        } else if e.name_lc.contains(t) {
            3.5
        } else if t.len() >= 4 && e.toks.iter().any(|k| k.len() >= 3 && one_edit(k, t)) {
            2.5
        } else {
            0.0
        }
    }

    fn folder_score(&self, t: &str, e: &Entry) -> f64 {
        let dir = parent(&e.path_lc);
        if dir.split('/').any(|c| c == t) {
            1.5
        } else if t.len() >= 3 && dir.contains(t) {
            1.0
        } else {
            0.0
        }
    }

    /// file id -> score for files whose text contains `t`.
    /// One-word terms also match longer words that start with them, and then one-typo spellings.
    fn content_matches(&self, t: &str) -> HashMap<u32, (f64, Option<u32>)> {
        let toks = tokens_of(t);
        let n = self.ix.files.len().max(1) as f64;
        let idf = |tid: u32| (1.0 + n / self.postings(tid).len().max(1) as f64).ln().min(6.0);
        let mut out: HashMap<u32, (f64, Option<u32>)> = HashMap::new();
        if toks.len() == 1 {
            let tok = toks[0].as_str();
            let mut cands: Vec<(u32, f64)> = self.term(tok).map(|id| (id, 1.0)).into_iter().collect();
            if tok.len() >= 3 {
                let start = self.ix.dict.lower_bound(tok);
                cands.extend(
                    (start..self.ix.dict.len())
                        .take_while(|&i| self.ix.dict.get(i).starts_with(tok))
                        .filter(|&i| self.ix.dict.get(i) != tok)
                        .take(24)
                        .map(|i| (i as u32, 0.6)),
                );
            }
            if cands.is_empty() && tok.len() >= 4 {
                let first = tok.chars().next();
                cands.extend(
                    (0..self.ix.dict.len()).map(|i| (i, self.ix.dict.get(i)))
                        .filter(|(_, d)| d.len().abs_diff(tok.len()) <= 1 && d.chars().next() == first && one_edit(d, tok))
                        .take(16)
                        .map(|(i, _)| (i as u32, 0.5)),
                );
            }
            for (tid, w) in cands {
                let s = idf(tid) * w;
                let alt = (w < 1.0).then_some(tid);
                for &f in self.postings(tid) {
                    let e = out.entry(f).or_insert((0.0, None));
                    if s > e.0 {
                        *e = (s, alt);
                    }
                }
            }
        } else if !toks.is_empty() {
            let Some(tids) = toks.iter().map(|t| self.term(t)).collect::<Option<Vec<u32>>>() else { return out };
            let rarest = *tids.iter().min_by_key(|&&t| self.postings(t).len()).unwrap();
            let s: f64 = tids.iter().map(|&t| idf(t)).sum::<f64>() * 0.9 / tids.len() as f64;
            for &f in self.postings(rarest) {
                let ft = &self.ix.files[f as usize].terms;
                if tids.iter().all(|t| ft.binary_search(t).is_ok()) {
                    out.insert(f, (s, None));
                }
            }
        }
        out
    }

    fn file_text(&self, id: u32) -> Option<String> {
        let f = self.ix.files.get(id as usize)?;
        if BINARY_EXT.contains(&split_name(&f.path).1.as_str()) {
            return None;
        }
        read_text(&Path::new(&self.ix.root).join(&f.path))
    }

    fn passes(&self, q: &Query, id: usize, neg: &[(String, Vec<u32>)]) -> bool {
        let e = &self.entries[id];
        if !q.exts.is_empty() && (e.is_dir || !q.exts.iter().any(|x| e.name_lc.ends_with(&format!(".{x}")))) {
            return false;
        }
        if !q.ins.iter().all(|i| parent(&e.path_lc).contains(i.as_str())) {
            return false;
        }
        if let Some((lo, hi)) = q.size {
            if e.is_dir || e.size < lo || e.size > hi {
                return false;
            }
        }
        if let Some((lo, hi)) = q.modified {
            if e.mtime < lo || e.mtime >= hi {
                return false;
            }
        }
        match q.is.as_deref() {
            Some("dir" | "folder") if !e.is_dir => return false,
            Some("file") if e.is_dir => return false,
            Some("dup" | "duplicate") if !self.is_dup(id as u32) => return false,
            _ => {}
        }
        for (n, tids) in neg {
            if e.name_lc.contains(n.as_str()) {
                return false;
            }
            if let Some(f) = self.ix.files.get(id).filter(|_| !e.is_dir && !tids.is_empty()) {
                if tids.iter().all(|t| f.terms.binary_search(t).is_ok()) {
                    return false;
                }
            }
        }
        true
    }

    fn search(&self, q: &Query, limit: usize, relate: bool, now: i64) -> Vec<Hit> {
        let neg: Vec<(String, Vec<u32>)> = q
            .neg
            .iter()
            .map(|n| {
                let tids: Option<Vec<u32>> = tokens_of(n).iter().map(|t| self.term(t)).collect();
                (n.clone(), tids.unwrap_or_default())
            })
            .collect();
        let pass: Vec<bool> = (0..self.entries.len()).map(|i| self.passes(q, i, &neg)).collect();

        let rel_set: Option<HashMap<u32, (f64, Rel, u32)>> = match &q.related {
            Some(p) => {
                let Some(id) = self.resolve(p) else { return vec![] };
                Some(self.related(id, 200).into_iter().map(|(n, r, w, via)| (n, (w, r, via.unwrap_or(id)))).collect())
            }
            None => None,
        };

        let mut terms: Vec<(&str, Mode)> = q.terms.iter().map(|t| (t.as_str(), Mode::Any)).collect();
        terms.extend(q.name_terms.iter().map(|t| (t.as_str(), Mode::Name)));
        terms.extend(q.content_terms.iter().map(|t| (t.as_str(), Mode::Content)));
        let phrase_words: Vec<String> = q.phrases.iter().flat_map(|p| tokens_of(p)).collect();
        terms.extend(phrase_words.iter().map(|t| (t.as_str(), Mode::Content)));
        let total = terms.len();

        let mut acc: HashMap<u32, Acc> = HashMap::new();
        for &(t, mode) in &terms {
            let mut per: HashMap<u32, (f64, f64, f64, Option<u32>)> = HashMap::new(); // name, folder, text, word matched
            if mode != Mode::Content {
                for (id, e) in self.entries.iter().enumerate().filter(|&(i, _)| pass[i]) {
                    let ns = self.name_score(t, e);
                    let fs = if mode == Mode::Any && ns == 0.0 { self.folder_score(t, e) } else { 0.0 };
                    if ns + fs > 0.0 {
                        per.insert(id as u32, (ns, fs, 0.0, None));
                    }
                }
            }
            if mode != Mode::Name {
                for (id, (s, alt)) in self.content_matches(t) {
                    if pass[id as usize] {
                        let e = per.entry(id).or_insert((0.0, 0.0, 0.0, None));
                        (e.2, e.3) = (s, alt);
                    }
                }
            }
            for (id, (ns, fs, cs, alt)) in per {
                let a = acc.entry(id).or_default();
                a.score += ns + fs + cs;
                a.matched += 1;
                if ns > 0.0 {
                    a.name.push(t.to_string());
                } else if fs > 0.0 {
                    a.folder.push(t.to_string());
                }
                if cs > 0.0 {
                    a.text += 1;
                    if let Some(w) = alt {
                        a.alt.push((t.to_string(), self.ix.dict.get(w as usize).to_string()));
                    }
                }
            }
        }

        let mut partial = false;
        if total == 0 {
            if rel_set.is_none() && !q.has_filters() {
                return vec![];
            }
            for id in (0..self.entries.len()).filter(|&i| pass[i]) {
                acc.insert(id as u32, Acc::default());
            }
        } else if total > 1 && !acc.values().any(|a| a.matched == total) {
            partial = true; // nothing has every term: fall back to "most terms"
        } else {
            acc.retain(|_, a| a.matched == total);
        }

        let mut hits: Vec<Hit> = Vec::new();
        for (id, a) in acc {
            let e = &self.entries[id as usize];
            let mut score = a.score;
            let mut why = Vec::new();
            let mut via = Vec::new();
            if let Some(rs) = &rel_set {
                let Some(&(w, r, from)) = rs.get(&id) else { continue };
                score += 3.0 * w;
                via.push((r.inverse(), from));
            }
            if partial {
                score *= a.matched as f64 / total as f64;
                why.push(format!("partial match {}/{total}", a.matched));
            }
            let age_days = (now - e.mtime).max(0) as f64 / DAY_MS as f64;
            score += 0.6 * (-age_days / 45.0).exp() - 0.03 * e.depth as f64;
            if !a.name.is_empty() {
                why.push(format!("name {}", quoted(&a.name)));
            }
            if !a.folder.is_empty() {
                why.push(format!("in folder {}", quoted(&a.folder)));
            }
            if a.text > 0 {
                why.push(format!("text has {}/{} terms", a.text, total));
            }
            for (q, w) in &a.alt {
                why.push(format!("“{w}” for “{q}”"));
            }
            let extra = a.alt.into_iter().map(|(_, w)| w).collect();
            hits.push(Hit { id, score, why, via, dups: 0, snippets: vec![], extra });
        }
        hits.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.id.cmp(&b.id)));

        if !q.phrases.is_empty() {
            hits.truncate(400);
            hits.retain_mut(|h| {
                let Some(text) = self.file_text(h.id) else { return false };
                let lc = text.to_lowercase();
                let ok = q.phrases.iter().all(|p| lc.contains(p.as_str()));
                if ok {
                    h.why.push(format!("phrase {}", quoted(&q.phrases)));
                }
                ok
            });
        }

        // Spread relevance along relationships: strong hits lift their relatives.
        if relate && total > 0 && !partial {
            let mut pos: HashMap<u32, usize> = hits.iter().enumerate().map(|(i, h)| (h.id, i)).collect();
            let seeds: Vec<(u32, f64)> = hits.iter().take(5).map(|h| (h.id, h.score)).collect();
            let mut added = 0;
            for (s, ss) in seeds {
                for &(n, r) in self.edges[s as usize].iter().take(40) {
                    let boost = 0.3 * r.weight() * ss;
                    match pos.get(&n) {
                        Some(&i) => {
                            if hits[i].via.len() < 4 {
                                hits[i].score += 0.5 * boost;
                                hits[i].via.push((r.inverse(), s));
                            }
                        }
                        None if added < 6 && pass[n as usize] && r != Rel::Dup => {
                            pos.insert(n, hits.len());
                            hits.push(Hit { id: n, score: boost, why: vec![], via: vec![(r.inverse(), s)], dups: 0, snippets: vec![], extra: vec![] });
                            added += 1;
                        }
                        None => {}
                    }
                }
            }
            for h in &mut hits {
                h.via.sort_by(|a, b| b.0.weight().total_cmp(&a.0.weight()));
                h.via.truncate(2);
            }
            hits.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.id.cmp(&b.id)));
        }

        // Collapse identical copies into one result.
        let mut seen: HashMap<(u64, u64), usize> = HashMap::new();
        let mut out: Vec<Hit> = Vec::new();
        for h in hits {
            if self.is_dup(h.id) {
                let f = &self.ix.files[h.id as usize];
                if let Some(&i) = seen.get(&(f.size, f.hash)) {
                    out[i].dups += 1;
                    continue;
                }
                seen.insert((f.size, f.hash), out.len());
            }
            out.push(h);
        }
        out.truncate(limit);

        let words: Vec<String> = q.words();
        for h in &mut out {
            let w: Vec<String> = words.iter().chain(&h.extra).cloned().collect();
            if !w.is_empty() {
                h.snippets = self.snippets(h.id, &w);
            }
        }
        out
    }

    fn snippets(&self, id: u32, words: &[String]) -> Vec<(usize, String)> {
        let Some(text) = self.file_text(id) else { return vec![] };
        let mut best: Vec<(usize, usize, String, u64)> = Vec::new(); // (hits, line no, text, which words)
        for (n, line) in text.lines().enumerate().take(20_000) {
            let lc = line.to_lowercase();
            let mask: u64 = words.iter().take(64).enumerate().filter(|(_, w)| lc.contains(w.as_str())).fold(0, |m, (i, _)| m | 1 << i);
            let k = mask.count_ones() as usize;
            if k == 0 {
                continue;
            }
            let t = line.trim();
            let shown: String = if t.chars().count() > 110 {
                let at = words.iter().filter_map(|w| t.to_lowercase().find(w.as_str())).min().unwrap_or(0);
                let start = t.char_indices().map(|(i, _)| i).take_while(|&i| i + 40 <= at).last().unwrap_or(0);
                format!("{}{}…", if start > 0 { "…" } else { "" }, t[start..].chars().take(100).collect::<String>())
            } else {
                t.to_string()
            };
            best.push((k, n + 1, shown, mask));
        }
        // best line first, then the line that adds the most words the first one lacks
        best.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        let mut pick: Vec<(usize, usize, String, u64)> = best.drain(..best.len().min(1)).collect();
        if let Some(first) = pick.first().map(|p| p.3) {
            let gain = |m: u64| (m & !first).count_ones();
            if let Some(i) = (0..best.len()).max_by(|&a, &b| gain(best[a].3).cmp(&gain(best[b].3)).then(best[b].1.cmp(&best[a].1))) {
                pick.push(best.swap_remove(i));
            }
        }
        pick.sort_by_key(|b| b.1);
        pick.into_iter().map(|(_, n, s, _)| (n, s)).collect()
    }
}

// ====================================================================== cli

const HELP: &str = "\
rz: a tiny relational search index for your files

USAGE
  rz index [ROOT]          build or refresh the index (unchanged files are reused)
  rz search QUERY...       search names, folders and file text
  rz related PATH          what goes with PATH: imports, links, copies, versions, tests, files edited together
  rz dups                  identical files and the space they waste
  rz stats                 what is in the index

QUERY
  cache router             every term must match a name, a folder or the text
  \"exact phrase\"  -draft   phrase / exclude
  name:readme  text:tls    look only in the name / only in the text
  ext:rs,toml  in:src/net  size:>1mb  size:<10k  is:dir|file|dup
  modified:<7d  (last 7 days)   modified:>30d  (older)   modified:>2024-06-01  (after)
  related:src/main.rs      restrict results to a file's relatives

OPTIONS
  -n N           number of results (default 10)
  --json         machine-readable output (search, related)
  --index FILE   index to use (default: nearest .rzindex in this or a parent folder, or $RZ_INDEX)
  --hidden       index dotfiles             --no-ignore   ignore .gitignore and the skip list
  --no-relate    don't add or boost results through relationships
";

struct Style(bool);
impl Style {
    fn c(&self, code: &str, s: &str) -> String {
        if self.0 { format!("\x1b[{code}m{s}\x1b[0m") } else { s.to_string() }
    }
}

fn human_size(n: u64) -> String {
    let (mut v, mut i) = (n as f64, 0);
    while v >= 1024.0 && i < 4 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{n} B") } else { format!("{v:.1} {}", ["B", "KB", "MB", "GB", "TB"][i]) }
}

fn human_age(ms: i64) -> String {
    let m = ms.max(0) / 60_000;
    match m {
        0 => "just now".into(),
        1..=59 => format!("{m}m ago"),
        60..=1439 => format!("{}h ago", m / 60),
        1440..=20159 => format!("{}d ago", m / 1440),
        20160..=86399 => format!("{}w ago", m / 10080),
        86400..=1051199 => format!("{}mo ago", m / 43200),
        _ => format!("{}y ago", m / 525600),
    }
}

fn json(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o + "\""
}

struct Args {
    pos: Vec<String>,
    opts: HashMap<String, String>,
    flags: HashSet<String>,
}

fn parse_args(argv: Vec<String>) -> Args {
    const VALUED: &[&str] = &["-n", "--limit", "--index", "--out"];
    const FLAGS: &[&str] = &["--json", "--hidden", "--no-ignore", "--no-relate", "-h", "--help"];
    let mut a = Args { pos: vec![], opts: HashMap::new(), flags: HashSet::new() };
    let mut it = argv.into_iter();
    while let Some(s) = it.next() {
        if VALUED.contains(&s.as_str()) {
            if let Some(v) = it.next() {
                a.opts.insert(s, v);
            }
        } else if FLAGS.contains(&s.as_str()) {
            a.flags.insert(s);
        } else {
            a.pos.push(s); // includes "-word", a search exclusion
        }
    }
    a
}

impl Args {
    fn opt(&self, k: &[&str]) -> Option<&str> {
        k.iter().find_map(|k| self.opts.get(*k)).map(String::as_str)
    }
    fn limit(&self) -> usize {
        self.opt(&["-n", "--limit"]).and_then(|v| v.parse().ok()).unwrap_or(10)
    }
}

fn find_index(a: &Args) -> Result<PathBuf, String> {
    if let Some(p) = a.opt(&["--index"]).map(PathBuf::from).or_else(|| std::env::var_os("RZ_INDEX").map(PathBuf::from)) {
        return Ok(p);
    }
    let mut dir = std::env::current_dir().map_err(|e| e.to_string())?;
    loop {
        if dir.join(INDEX_FILE).is_file() {
            return Ok(dir.join(INDEX_FILE));
        }
        if !dir.pop() {
            return Err("no index here. Run `rz index [ROOT]` first, or pass --index FILE.".into());
        }
    }
}

fn open_db(a: &Args) -> Result<(Db, PathBuf), String> {
    let p = find_index(a)?;
    let t = Instant::now();
    let ix = load(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    let t_load = t.elapsed();
    let db = Db::new(ix);
    if std::env::var_os("RZ_TIMING").is_some() {
        eprintln!("load {:?}, prepare {:?}", t_load, t.elapsed() - t_load);
    }
    Ok((db, p))
}

fn print_hits(db: &Db, hits: &[Hit], st: &Style, now: i64) {
    if hits.is_empty() {
        println!("{}", st.c("2", "no matches"));
        return;
    }
    for (n, h) in hits.iter().enumerate() {
        let e = &db.entries[h.id as usize];
        let (shown, meta) = if e.is_dir {
            (format!("{}/", e.path), format!("folder · {} · {}", human_size(e.size), human_age(now - e.mtime)))
        } else {
            (e.path.clone(), format!("{} · {}", human_size(e.size), human_age(now - e.mtime)))
        };
        let dups = if h.dups > 0 { st.c("2", &format!("  (+{} identical)", h.dups)) } else { String::new() };
        println!("{:>3}  {}  {}{}", n + 1, st.c("1;36", &shown), st.c("2", &meta), dups);
        if !h.why.is_empty() {
            println!("     {}", st.c("2", &h.why.join(" · ")));
        }
        for (line, text) in &h.snippets {
            println!("     {} {}", st.c("33", &format!("{line:>4}│")), text);
        }
        for (r, from) in &h.via {
            println!("     {}", st.c("35", &format!("↳ {} {}", r.label(), db.entries[*from as usize].path)));
        }
    }
}

fn hits_json(db: &Db, hits: &[Hit]) -> String {
    let items: Vec<String> = hits
        .iter()
        .map(|h| {
            let e = &db.entries[h.id as usize];
            let why: Vec<String> = h.why.iter().map(|w| json(w)).collect();
            let via: Vec<String> = h.via.iter().map(|(r, f)| format!("{{\"relation\":{},\"path\":{}}}", json(r.label()), json(&db.entries[*f as usize].path))).collect();
            let sn: Vec<String> = h.snippets.iter().map(|(l, t)| format!("{{\"line\":{l},\"text\":{}}}", json(t))).collect();
            format!(
                "{{\"path\":{},\"is_dir\":{},\"size\":{},\"modified_ms\":{},\"score\":{:.3},\"identical_copies\":{},\"why\":[{}],\"via\":[{}],\"snippets\":[{}]}}",
                json(&e.path), e.is_dir, e.size, e.mtime, h.score, h.dups, why.join(","), via.join(","), sn.join(",")
            )
        })
        .collect();
    format!("[{}]", items.join(",\n "))
}

fn cmd_index(a: &Args, st: &Style) -> Result<(), String> {
    let root = PathBuf::from(a.pos.get(1).map_or(".", String::as_str));
    let out = a.opt(&["--out", "--index"]).map(PathBuf::from).unwrap_or_else(|| root.join(INDEX_FILE));
    let o = WalkOpts { hidden: a.flags.contains("--hidden"), no_ignore: a.flags.contains("--no-ignore") };
    let old = out.is_file().then(|| load(&out).ok()).flatten();
    let (ix, r) = build(&root, old, o).map_err(|e| format!("{}: {e}", root.display()))?;
    save(&ix, &out).map_err(|e| format!("cannot write {}: {e}", out.display()))?;
    let size = fs::metadata(&out).map_or(0, |m| m.len());
    println!(
        "{} {} files in {} ms  ({} new · {} changed · {} removed · {} unchanged)",
        st.c("32", "indexed"), r.files, r.ms, r.new, r.changed, r.removed, r.reused
    );
    println!("{} {} ({})", st.c("2", "→"), out.display(), human_size(size));
    Ok(())
}

fn cmd_related(a: &Args, st: &Style) -> Result<(), String> {
    let p = a.pos.get(1).ok_or("usage: rz related PATH")?;
    let (db, _) = open_db(a)?;
    let id = db.resolve(p).ok_or_else(|| format!("no single file matches `{p}`; try a longer path"))?;
    let rel = db.related(id, a.limit() * 3);
    if a.flags.contains("--json") {
        let items: Vec<String> = rel
            .iter()
            .map(|(n, r, w, via)| {
                format!(
                    "{{\"path\":{},\"relation\":{},\"weight\":{:.2},\"via\":{}}}",
                    json(&db.entries[*n as usize].path), json(r.label()), w,
                    via.map_or("null".into(), |v| json(&db.entries[v as usize].path))
                )
            })
            .collect();
        println!("[{}]", items.join(",\n "));
        return Ok(());
    }
    let e = &db.entries[id as usize];
    println!("{}  {}", st.c("1;36", &e.path), st.c("2", &format!("{} · {}", human_size(e.size), human_age(now_ms() - e.mtime))));
    if rel.is_empty() {
        println!("  {}", st.c("2", "no relationships found"));
    }
    for r in Rel::ALL {
        let group: Vec<_> = rel.iter().filter(|x| x.1 == r && x.3.is_none()).collect();
        if !group.is_empty() {
            println!("\n  {}", st.c("1", r.label()));
            group.iter().for_each(|x| println!("    {}", db.entries[x.0 as usize].path));
        }
    }
    let far: Vec<_> = rel.iter().filter(|x| x.3.is_some()).collect();
    if !far.is_empty() {
        println!("\n  {}", st.c("1", "two steps away"));
        for (n, r, _, via) in far {
            println!("    {}  {}", db.entries[*n as usize].path, st.c("2", &format!("({} {})", r.inverse().label(), db.entries[via.unwrap() as usize].path)));
        }
    }
    Ok(())
}

fn cmd_dups(a: &Args, st: &Style) -> Result<(), String> {
    let (db, _) = open_db(a)?;
    let mut groups: HashMap<(u64, u64), Vec<u32>> = HashMap::new();
    for (i, f) in db.ix.files.iter().enumerate() {
        if db.is_dup(i as u32) {
            groups.entry((f.size, f.hash)).or_default().push(i as u32);
        }
    }
    let mut g: Vec<_> = groups.into_iter().collect();
    g.sort_by_key(|((size, _), v)| std::cmp::Reverse(size * (v.len() as u64 - 1)));
    let wasted: u64 = g.iter().map(|((s, _), v)| s * (v.len() as u64 - 1)).sum();
    if g.is_empty() {
        println!("{}", st.c("2", "no identical files"));
        return Ok(());
    }
    println!("{} groups of identical files, {} reclaimable\n", g.len(), st.c("1", &human_size(wasted)));
    for ((size, _), ids) in g.iter().take(a.limit()) {
        println!("{} × {}", ids.len(), human_size(*size));
        ids.iter().for_each(|&i| println!("    {}", db.entries[i as usize].path));
    }
    Ok(())
}

fn cmd_stats(a: &Args, st: &Style) -> Result<(), String> {
    let (db, p) = open_db(a)?;
    let files = &db.ix.files;
    let dirs = db.entries.len() - files.len();
    let bytes: u64 = files.iter().map(|f| f.size).sum();
    println!("{}", st.c("1", &db.ix.root));
    println!("  {} files in {} folders, {}", files.len(), dirs, human_size(bytes));
    println!("  {} files with searchable text, {} distinct words", files.iter().filter(|f| !f.terms.is_empty()).count(), db.ix.dict.len());
    println!("  index: {} ({})", p.display(), human_size(fs::metadata(&p).map_or(0, |m| m.len())));
    let mut counts: HashMap<Rel, usize> = HashMap::new();
    for e in &db.edges {
        for (_, r) in e {
            *counts.entry(*r).or_default() += 1;
        }
    }
    println!("\n  {}", st.c("1", "relationships"));
    for r in Rel::ALL.into_iter().filter(|r| !matches!(r, Rel::RefBy | Rel::Sibling)) {
        let n = counts.get(&r).copied().unwrap_or(0);
        println!("    {:<22} {}", r.label(), if r == Rel::Refs { n } else { n / 2 });
    }
    let mut exts: HashMap<String, usize> = HashMap::new();
    for f in files {
        let e = split_name(f.path.rsplit('/').next().unwrap()).1;
        *exts.entry(if e.is_empty() { "(none)".into() } else { e }).or_default() += 1;
    }
    let mut ev: Vec<_> = exts.into_iter().collect();
    ev.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let top: Vec<String> = ev.iter().take(8).map(|(e, n)| format!("{e} {n}")).collect();
    println!("\n  {} {}", st.c("1", "top types"), top.join(" · "));
    Ok(())
}

fn run() -> Result<(), String> {
    let a = parse_args(std::env::args().skip(1).collect());
    let st = Style(io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none());
    let cmd = a.pos.first().map_or("help", String::as_str);
    if a.flags.contains("-h") || a.flags.contains("--help") || cmd == "help" {
        print!("{HELP}");
        return Ok(());
    }
    match cmd {
        "index" | "i" => cmd_index(&a, &st),
        "search" | "s" => {
            let text = a.pos[1..].join(" ");
            if text.trim().is_empty() {
                return Err("usage: rz search QUERY...".into());
            }
            let (db, _) = open_db(&a)?;
            let now = now_ms();
            let hits = db.search(&Query::parse(&text, now), a.limit(), !a.flags.contains("--no-relate"), now);
            if a.flags.contains("--json") {
                println!("{}", hits_json(&db, &hits));
            } else {
                print_hits(&db, &hits, &st, now);
            }
            Ok(())
        }
        "related" | "r" => cmd_related(&a, &st),
        "dups" => cmd_dups(&a, &st),
        "stats" => cmd_stats(&a, &st),
        other => Err(format!("unknown command `{other}`; try `rz help`")),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("rz: {e}");
            ExitCode::FAILURE
        }
    }
}

// ==================================================================== tests

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_split() {
        assert_eq!(split_ident("parseHTTPRequest_v2"), ["parse", "http", "request", "v2"]);
        let t = tokens_of("let lruCache = new_value; the 123456");
        assert!(t.contains(&"lrucache".into()) && t.contains(&"lru".into()) && t.contains(&"cache".into()));
        assert!(t.contains(&"new_value".into()) && t.contains(&"value".into()));
        assert!(!t.contains(&"the".into()) && !t.contains(&"123456".into()));
    }

    #[test]
    fn versions_and_companions() {
        for s in ["report_v2", "Report-final", "report copy", "report (1)", "report_2", "report.rev3"] {
            assert_eq!(version_stem(s), "report", "{s}");
        }
        assert_eq!(version_stem("v2"), "v2");
        for s in ["test_cache", "cache_test", "cache.spec", "Cache.module", "cache"] {
            assert_eq!(companion_core(s), "cache", "{s}");
        }
    }

    #[test]
    fn small_helpers() {
        assert!(glob(b"*.log", b"a.log") && glob(b"build*", b"build-x") && !glob(b"*.log", b"a.txt"));
        assert!(one_edit("cache", "cahce") && one_edit("cache", "cach") && one_edit("cache", "caches") && !one_edit("cache", "cake"));
        assert_eq!(join_norm("a/b", "../c.rs").as_deref(), Some("a/c.rs"));
        assert_eq!(join_norm("", "../x"), None);
        assert_eq!(parse_size(">1mb"), Some((1048577, u64::MAX)));
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2024, 3, 1), 19783);
    }

    #[test]
    fn query_parsing() {
        let q = Query::parse(r#"cache "hit rate" -draft ext:rs,toml src/net size:<10k modified:<7d http://x"#, 1_000 * DAY_MS);
        assert_eq!(q.terms, ["cache", "http://x"]);
        assert_eq!(q.phrases, ["hit rate"]);
        assert_eq!(q.neg, ["draft"]);
        assert_eq!(q.exts, ["rs", "toml"]);
        assert_eq!(q.ins, ["src/net"]);
        assert_eq!(q.size, Some((0, 10239)));
        assert_eq!(q.modified, Some((993 * DAY_MS, i64::MAX)));
    }

    #[test]
    fn refs_are_found() {
        let r = extract_refs("mod cache;\nuse crate::net::http;\nsee [guide](docs/guide.md), e.g. this", "rs");
        assert!(r.contains(&"~cache.rs".into()) && r.contains(&"~net.rs".into()) && r.contains(&"docs/guide.md".into()));
        assert!(!r.iter().any(|x| x.contains("e.g")));
        let r = extract_refs("from app.models import User\nimport utils\nconst x = require('./lib/db')", "py");
        assert!(r.contains(&"~app/models.py".into()) && r.contains(&"~utils.py".into()) && r.contains(&"./lib/db".into()));
    }

    fn fixture() -> PathBuf {
        let root = std::env::temp_dir().join(format!("rz-lite-{}-{}", std::process::id(), now_ms()));
        let w = |p: &str, s: &str| {
            let f = root.join(p);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, s).unwrap();
        };
        w("proj/Cargo.toml", "[package]\nname = \"proj\"\n");
        w("proj/src/main.rs", "mod cache;\nmod net;\nfn main() { cache::evict(); }\n");
        w("proj/src/cache.rs", "//! LRU cache with eviction\npub fn evict() {}\n");
        w("proj/src/net/mod.rs", "use crate::cache;\npub fn fetch() {}\n");
        w("proj/README.md", "# Proj\nSee [the cache](src/cache.rs). Handles certificate rotation.\n");
        w("notes/budget_v1.txt", "quarterly budget draft\n");
        w("notes/budget_v2.txt", "quarterly budget revised\n");
        w("notes/budget_final.txt", "quarterly budget approved\n");
        w("app/models.py", "class User: pass\n");
        w("app/views.py", "from app.models import User\n");
        w("app/test_views.py", "import views\n");
        w("copies/a.bin.txt", "same bytes here\n");
        w("copies/b.txt", "same bytes here\n");
        w("web/.gitignore", "dist/\n");
        w("web/dist/bundle.js", "minified quarterly\n");
        w("photo.png", "\u{0}\u{1}not text quarterly");
        root
    }

    fn paths(db: &Db, q: &str) -> Vec<String> {
        let now = now_ms();
        db.search(&Query::parse(q, now), 10, true, now).iter().map(|h| db.entries[h.id as usize].path.clone()).collect()
    }

    #[test]
    fn end_to_end() {
        let root = fixture();
        let (ix, rep) = build(&root, None, WalkOpts::default()).unwrap();
        assert_eq!(rep.files, 14, "gitignored dist/ and the dotfile are skipped");
        let idx = root.join(INDEX_FILE);
        save(&ix, &idx).unwrap();
        let db = Db::new(load(&idx).unwrap());

        // names beat text, typos and prefixes work, snippets have line numbers
        assert_eq!(paths(&db, "cache")[0], "proj/src/cache.rs");
        assert_eq!(paths(&db, "cahce")[0], "proj/src/cache.rs");
        assert!(paths(&db, "evic").contains(&"proj/src/cache.rs".to_string()));
        let now = now_ms();
        let h = db.search(&Query::parse("eviction", now), 5, true, now);
        assert_eq!(h[0].snippets[0].0, 1);
        let h = db.search(&Query::parse("evictoin", now), 5, true, now);
        assert!(h[0].why.iter().any(|w| w.contains("“eviction”")) && !h[0].snippets.is_empty());

        // filters, phrases, exclusions
        assert_eq!(paths(&db, "quarterly ext:txt").len(), 3);
        assert!(!paths(&db, "quarterly").iter().any(|p| p.contains("dist") || p.ends_with(".png")));
        assert_eq!(paths(&db, "\"budget revised\"")[0], "notes/budget_v2.txt"); // its versions follow
        assert_eq!(db.search(&Query::parse("\"budget revised\"", now_ms()), 10, false, now_ms()).len(), 1);
        assert_eq!(paths(&db, "budget -approved -revised"), ["notes/budget_v1.txt"]);
        assert!(paths(&db, "is:dir proj").contains(&"proj".to_string()));
        assert!(paths(&db, "quarterly modified:>1d").is_empty());

        // relationships
        let rel = |p: &str| -> Vec<(String, Rel)> {
            db.related(db.resolve(p).unwrap(), 50).into_iter().filter(|x| x.3.is_none()).map(|x| (db.entries[x.0 as usize].path.clone(), x.1)).collect()
        };
        let c = rel("proj/src/cache.rs");
        assert!(c.contains(&("proj/src/main.rs".into(), Rel::RefBy)));
        assert!(c.contains(&("proj/README.md".into(), Rel::RefBy)));
        assert!(c.contains(&("proj/src/net/mod.rs".into(), Rel::RefBy)), "use crate:: resolves upwards");
        assert!(rel("app/views.py").contains(&("app/models.py".into(), Rel::Refs)));
        assert!(rel("app/models.py").contains(&("app/views.py".into(), Rel::RefBy)) && rel("app/views.py").iter().any(|x| x.0 == "app/test_views.py"));
        assert!(rel("notes/budget_v1.txt").contains(&("notes/budget_final.txt".into(), Rel::Version)));
        assert!(rel("copies/b.txt").contains(&("copies/a.bin.txt".into(), Rel::Dup)));

        // search pulls in relatives and says why; identical copies collapse
        let h = db.search(&Query::parse("eviction", now), 10, true, now);
        assert!(h.iter().any(|h| db.entries[h.id as usize].path == "proj/src/main.rs" && h.via[0].0 == Rel::RefBy || h.via.iter().any(|v| v.0 == Rel::Refs)));
        let h = db.search(&Query::parse("same bytes", now), 10, true, now);
        assert_eq!((h.len(), h[0].dups), (1, 1));
        let r = paths(&db, "related:proj/src/cache.rs");
        assert!(r.contains(&"proj/src/main.rs".to_string()) && r.contains(&"proj/README.md".to_string()));

        // incremental refresh
        fs::write(root.join("proj/src/cache.rs"), "//! zebra cache\n").unwrap();
        fs::remove_file(root.join("app/test_views.py")).unwrap();
        fs::write(root.join("notes/new.md"), "hello\n").unwrap();
        let (ix2, r2) = build(&root, Some(load(&idx).unwrap()), WalkOpts::default()).unwrap();
        assert_eq!((r2.new, r2.changed, r2.removed, r2.reused), (1, 1, 1, 12));
        let db2 = Db::new(ix2);
        assert_eq!(paths(&db2, "zebra")[0], "proj/src/cache.rs");

        // corruption is an error, not a crash
        let good = fs::read(&idx).unwrap();
        for cut in [3, 10, good.len() / 2, good.len() - 1] {
            fs::write(&idx, &good[..cut]).unwrap();
            assert!(load(&idx).is_err(), "truncated at {cut}");
        }
        let _ = fs::remove_dir_all(&root);
    }
}
