# rhizome-lite

**A tiny search index for your files, where files know their relatives.**

`rz` indexes file names, folders and file text, then works out how your files relate to each other:

| relationship | how it is found |
|---|---|
| **references / referenced by** | `mod`/`use crate::` (Rust), `import`/`from` (Python), `./relative` imports (JS/TS), `#include "x.h"`, markdown links, any path-like mention such as `docs/guide.md` |
| **identical to** | same size and same content hash (only files that share a size are hashed) |
| **other version of** | `report_v1.md`, `report_v2.md`, `report_final.md`, `report (1).md`, `report copy.md` in one folder |
| **companion of** | `cache.py` + `test_cache.py`, `foo.c` + `foo.h`, `Button.tsx` + `Button.module.css` |
| **edited together with** | small groups of files saved within a minute of each other |

Search uses those links. The best matches pass some of their score to their relatives, so searching for a function also turns up the file that imports it and its test. Every result says why it is there.

One Rust file, **no dependencies**, a ~750 KB binary.

```
$ rz search cahce evict
  1  src/cache.rs  4.1 KB · 2h ago
     name “cahce” · text has 2/2 terms · “cache” for “cahce”
        1│ //! LRU cache with eviction
       14│ pub fn evict(&mut self) {
  2  src/main.rs  1.2 KB · 2h ago
     ↳ references src/cache.rs
  3  src/cache_test.rs  2.0 KB · 3d ago
     ↳ companion of src/cache.rs
```

## Install

```sh
cargo install --path .        # or: cargo build --release  →  target/release/rz
```

## Use

```sh
rz index ~/projects/app       # writes ~/projects/app/.rzindex; run again to refresh (unchanged files are reused)
cd ~/projects/app
rz search router timeout      # finds the nearest .rzindex in this folder or a parent
rz related src/router.rs      # everything that goes with this file
rz dups                       # identical files and the space they waste
rz stats
```

### Query language

| you type | it means |
|---|---|
| `cache router` | every term must match a file's name, a folder on its path, or its text |
| `"hit rate"` | exact phrase in the text |
| `-draft` | leave out results whose name or text contains *draft* |
| `name:readme` · `text:tls` | look only in names · only in text |
| `ext:rs,toml` | by extension |
| `in:src/net` or just `src/net` | inside a folder (any term with a `/` is a folder filter) |
| `size:>1mb` · `size:<10k` | by size |
| `modified:<7d` · `modified:>30d` | changed in the last 7 days · not changed for 30 days (units: `m h d w mo y`) |
| `modified:>2024-06-01` · `modified:2024-06-01` | after a date · on that day |
| `is:dir` · `is:file` · `is:dup` | folders only · files only · files with identical copies |
| `related:src/main.rs` | only that file's relatives (add terms to search within them) |

Name matches rank above text matches: exact name, then a word in the name (`HttpServer.java` has the words *http* and *server*), then a name prefix, then a substring, then a one-typo match. In the text, a word also matches longer words that start with it (`evict` finds *eviction*), and, if nothing does, one-typo spellings. Recently changed and shallower files get a small boost. Identical copies fold into one result.

Options: `-n N` result count · `--json` for scripts and editor plugins · `--index FILE` (or `$RZ_INDEX`) · `--hidden` to index dotfiles · `--no-ignore` to ignore `.gitignore` and the default skip list · `--no-relate` to turn off relationship boosting.

## What gets indexed

- Every file under the root. Symlinks are never followed.
- Skipped: `.gitignore` and `.rzignore` patterns (`*`, `?`, `!`, `dir/`, `/anchored`); dotfiles; `.git`, `node_modules`, `target`, `__pycache__`, `.venv` and similar folders.
- Text: the first 256 KB of each non-binary file, split into words. Identifiers are also split into parts (`parseHTTPRequest` → *parse*, *http*, *request*). Stopwords and hash-like strings are dropped.
- Folders are searchable by name; they are derived from file paths, not stored.

## How small is it?

Measured on `/usr/share` (44,616 files, 1.1 GB, 1M distinct words), 2 CPU cores:

| | |
|---|---|
| first index | 10 s |
| refresh, nothing changed | 2.2 s |
| index file | 22 MB |
| one search, including loading the index | ≈ 0.35 s |

On a typical project folder all of these are effectively instant. Set `RZ_TIMING=1` to see load and preparation times.

## Index format

A single binary file (`RZL3`): the root path, a front-coded sorted dictionary, then each file's path, size, modification time, content hash, delta-coded word ids and outgoing references, then the precomputed relationship list. Writes go to a temporary file that is renamed into place, so a crash never leaves a half-written index. Postings and folder entries are rebuilt in memory when the index loads.

## Development

```sh
cargo test
```

## License

MIT
