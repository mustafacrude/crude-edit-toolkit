//! Decides where every Drive item goes on this computer and what has to be downloaded.
//!
//! Drive allows things a disk doesn't: two files or folders with one name, names that differ
//! only by case, and characters Windows refuses. All of that is settled here, by file ID and
//! before anything is downloaded, so nothing is dropped without being reported and a second
//! run comes to the same answer. No I/O, so it can all be tested.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use serde::Serialize;

/// Which computer's file name rules apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rules {
    Windows,
    Mac,
}

impl Rules {
    pub const HERE: Rules = if cfg!(windows) {
        Rules::Windows
    } else {
        Rules::Mac
    };
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Folder,
    File {
        size: u64,
        md5: Option<String>,
        can_download: bool,
    },
    /// A Google Doc, Sheet and so on: there's no file to download. Holds what it is.
    Native(&'static str),
    /// A shortcut whose target is gone, or not shared with this account.
    BrokenShortcut,
    /// A shortcut to a folder it is inside of.
    Loop,
}

/// One thing in the Drive folder. Shortcuts are already followed: they have their own name
/// and place, and their target's ID and contents.
#[derive(Clone, Debug)]
pub struct Node {
    pub id: String,
    pub name: String,
    /// Position of the folder it's in. None for things at the top.
    /// A folder always comes before what's in it.
    pub parent: Option<usize>,
    pub kind: Kind,
    pub created_ms: i64,
    pub modified_ms: i64,
    pub resource_key: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Renamed {
    /// Something else in the folder has that name.
    Duplicate,
    /// This computer doesn't allow the name as it is.
    NotAllowed,
}

/// How rclone fetches a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    /// With the other files of a [`CopyRoot`], by its path below that root.
    Copy { root: usize, path: String },
    /// On its own, by ID: its name on disk isn't its name in Drive, or isn't unique there.
    ById,
}

/// A Drive folder one `rclone copy` starts from. A folder whose own name can't be used to
/// find it (a duplicate, or a changed name) gets one, so what's inside is found by ID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyRoot {
    /// None: the shared folder itself.
    pub node: Option<usize>,
    /// Its place below the destination, "/" between folders. Empty for the shared folder.
    pub local: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placed {
    /// Place below the destination, "/" between folders.
    pub local: String,
    pub renamed: Option<Renamed>,
    /// Files only.
    pub route: Option<Route>,
}

#[derive(Debug)]
pub struct Layout {
    /// One per node, in the same order.
    pub placed: Vec<Placed>,
    pub roots: Vec<CopyRoot>,
}

/// Longest name Windows and macOS both take, in UTF-16 units and in UTF-8 bytes.
const MAX_NAME: usize = 255;

fn fits(name: &str, rules: Rules) -> bool {
    match rules {
        Rules::Windows => name.encode_utf16().count() <= MAX_NAME,
        Rules::Mac => name.len() <= MAX_NAME,
    }
}

/// "clip.v2" and ".mp4". A leading dot doesn't start an extension.
fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 && name.len() - i <= 12 => name.split_at(i),
        _ => (name, ""),
    }
}

/// `stem` + `tail`, with the stem cut short if the whole wouldn't fit on disk.
fn join_fitting(stem: &str, tail: &str, rules: Rules) -> String {
    let mut stem = stem.to_string();
    while !fits(&format!("{stem}{tail}"), rules) && stem.pop().is_some() {}
    format!("{stem}{tail}")
}

/// The nearest name this computer allows. Forbidden characters become their full-width
/// look-alikes, as rclone does.
pub fn allowed_name(name: &str, rules: Rules) -> String {
    let mut out: String = name
        .chars()
        .map(|c| match (rules, c) {
            (_, '/') => '\u{ff0f}',
            (_, '\0') => '_',
            (Rules::Mac, c) => c,
            (Rules::Windows, '"' | '*' | ':' | '<' | '>' | '?' | '\\' | '|') => {
                char::from_u32(c as u32 + 0xfee0).unwrap_or('_')
            }
            (Rules::Windows, c) if c.is_ascii_control() => '_',
            (Rules::Windows, c) => c,
        })
        .collect();
    if rules == Rules::Windows {
        // Windows drops these from the end of a name without saying so.
        out.truncate(out.trim_end_matches([' ', '.']).len());
        let device = out.split('.').next().unwrap_or("").trim_end();
        let upper = device.to_ascii_uppercase();
        let numbered = |prefix: &str| {
            upper
                .strip_prefix(prefix)
                .is_some_and(|n| n.chars().count() == 1 && "123456789¹²³".contains(n))
        };
        if ["CON", "PRN", "AUX", "NUL"].contains(&upper.as_str())
            || numbered("COM")
            || numbered("LPT")
        {
            out.insert(device.len(), '_');
        }
    }
    if out.is_empty() || out == "." || out == ".." {
        out = "_".repeat(name.chars().count().clamp(1, 8));
    }
    if !fits(&out, rules) {
        let (stem, ext) = split_ext(&out);
        out = join_fitting(stem, ext, rules);
    }
    out
}

/// A name as rclone writes it in paths: "/" and control characters can't appear as they are,
/// and what stands in for them is marked when it was really in the name.
pub fn rclone_name(name: &str) -> String {
    match name {
        "." => return "\u{ff0e}".into(),
        ".." => return "\u{ff0e}\u{ff0e}".into(),
        "\u{ff0e}" => return "\u{201b}\u{ff0e}".into(),
        "\u{ff0e}\u{ff0e}" => return "\u{201b}\u{ff0e}\u{201b}\u{ff0e}".into(),
        _ => {}
    }
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        match c {
            '\0'..='\x1f' => out.push(char::from_u32(0x2400 + c as u32).unwrap_or('_')),
            '\x7f' => out.push('\u{2421}'),
            '/' => out.push('\u{ff0f}'),
            '\u{2400}'..='\u{241f}' | '\u{2421}' | '\u{ff0f}' | '\u{201b}' => {
                out.push('\u{201b}');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out
}

/// Names that clash on disk: Windows and macOS both ignore case.
fn clash_key(name: &str) -> String {
    name.to_lowercase()
}

/// Works out where everything goes.
pub fn lay_out(nodes: &[Node], rules: Rules) -> Layout {
    let on_disk = |n: &Node| matches!(n.kind, Kind::Folder | Kind::File { .. });

    let mut folders: HashMap<Option<usize>, Vec<usize>> = HashMap::new();
    for (i, node) in nodes.iter().enumerate().filter(|(_, n)| on_disk(n)) {
        folders.entry(node.parent).or_default().push(i);
    }

    let mut names: Vec<(String, Option<Renamed>)> = nodes
        .iter()
        .map(|n| {
            let name = allowed_name(&n.name, rules);
            let renamed = (name != n.name && on_disk(n)).then_some(Renamed::NotAllowed);
            (name, renamed)
        })
        .collect();
    // Shares its name with a neighbour, so neither can be found by path in Drive.
    let mut shared = vec![false; nodes.len()];

    for siblings in folders.values() {
        let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
        for &i in siblings {
            groups.entry(clash_key(&names[i].0)).or_default().push(i);
        }
        // A new name must not take one that something else already has.
        let mut taken: HashSet<String> = groups.keys().cloned().collect();
        let mut clashes: Vec<Vec<usize>> = groups.into_values().filter(|g| g.len() > 1).collect();
        for group in &mut clashes {
            // Oldest first, then by ID. Never by the order Google listed them in, which can
            // change between runs.
            group.sort_by(|&a, &b| order(&nodes[a], &nodes[b]));
        }
        clashes.sort_by(|a, b| order(&nodes[a[0]], &nodes[b[0]]));
        for group in clashes {
            for (place, &i) in group.iter().enumerate() {
                shared[i] = true;
                if place == 0 {
                    continue;
                }
                let (stem, ext) = if nodes[i].kind == Kind::Folder {
                    (names[i].0.as_str(), "")
                } else {
                    split_ext(&names[i].0)
                };
                let new = (place + 1..)
                    .map(|n| join_fitting(stem, &format!(" ({n}){ext}"), rules))
                    .find(|name| !taken.contains(&clash_key(name)))
                    .expect("numbers don't run out");
                taken.insert(clash_key(&new));
                names[i] = (new, Some(Renamed::Duplicate));
            }
        }
    }

    let mut roots = vec![CopyRoot {
        node: None,
        local: String::new(),
    }];
    let mut placed: Vec<Placed> = Vec::with_capacity(nodes.len());
    // For folders: the root they're copied from, and their path below it.
    let mut below: Vec<(usize, String)> = Vec::with_capacity(nodes.len());
    let join = |dir: &str, name: &str| {
        if dir.is_empty() {
            name.to_string()
        } else {
            format!("{dir}/{name}")
        }
    };
    for (i, node) in nodes.iter().enumerate() {
        let (name, renamed) = &names[i];
        let (local, (root, dir)) = match node.parent {
            Some(p) => (join(&placed[p].local, name), below[p].clone()),
            None => (name.clone(), (0, String::new())),
        };
        let plain = !shared[i] && *name == node.name && rclone_name(name) == *name;
        let route = match node.kind {
            Kind::File { .. } if plain => Some(Route::Copy {
                root,
                path: join(&dir, name),
            }),
            Kind::File { .. } => Some(Route::ById),
            _ => None,
        };
        below.push(if node.kind == Kind::Folder && !plain {
            roots.push(CopyRoot {
                node: Some(i),
                local: local.clone(),
            });
            (roots.len() - 1, String::new())
        } else {
            (root, join(&dir, name))
        });
        placed.push(Placed {
            local,
            renamed: *renamed,
            route,
        });
    }
    Layout { placed, roots }
}

fn order(a: &Node, b: &Node) -> Ordering {
    a.created_ms
        .cmp(&b.created_ms)
        .then_with(|| a.id.cmp(&b.id))
        // The same file twice (itself and a shortcut to it).
        .then_with(|| a.name.cmp(&b.name))
}

/// What's already on this computer where a file should go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Local {
    Nothing,
    File {
        size: u64,
        modified_ms: Option<i64>,
    },
    /// A folder, or something else that isn't a file.
    InTheWay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Missing,
    Done,
    Differs,
    InTheWay,
}

/// Memory cards and some external drives keep times only to 2 seconds.
const SAME_TIME_MS: i64 = 2000;

/// Whether a file still has to be downloaded. `local_md5` reads the whole local file, so it's
/// only called when the size matches and the time doesn't.
pub fn compare(
    size: u64,
    modified_ms: i64,
    md5: Option<&str>,
    local: Local,
    local_md5: impl FnOnce() -> Option<String>,
) -> State {
    match local {
        Local::Nothing => State::Missing,
        Local::InTheWay => State::InTheWay,
        Local::File { size: have, .. } if have != size => State::Differs,
        Local::File {
            modified_ms: Some(t),
            ..
        } if (t - modified_ms).abs() <= SAME_TIME_MS => State::Done,
        Local::File { .. } => match (md5, local_md5()) {
            (Some(theirs), Some(ours)) if theirs.eq_ignore_ascii_case(&ours) => State::Done,
            _ => State::Differs,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(id: &str, name: &str, parent: Option<usize>) -> Node {
        Node {
            id: id.into(),
            name: name.into(),
            parent,
            kind: Kind::File {
                size: 1,
                md5: None,
                can_download: true,
            },
            created_ms: 0,
            modified_ms: 0,
            resource_key: None,
        }
    }

    fn folder(id: &str, name: &str, parent: Option<usize>) -> Node {
        Node {
            kind: Kind::Folder,
            ..file(id, name, parent)
        }
    }

    fn made(node: Node, created_ms: i64) -> Node {
        Node { created_ms, ..node }
    }

    /// ID to place on disk.
    fn places(nodes: &[Node], rules: Rules) -> HashMap<String, String> {
        let layout = lay_out(nodes, rules);
        nodes
            .iter()
            .zip(layout.placed)
            .map(|(n, p)| (n.id.clone(), p.local))
            .collect()
    }

    #[test]
    fn ordinary_folders_are_one_plain_copy() {
        let nodes = [
            folder("d", "Day 1", None),
            file("a", "A001.mp4", Some(0)),
            file("b", "notes [final].txt", None),
        ];
        let layout = lay_out(&nodes, Rules::Windows);
        assert_eq!(layout.roots.len(), 1);
        assert_eq!(
            layout.placed[1].route,
            Some(Route::Copy {
                root: 0,
                path: "Day 1/A001.mp4".into()
            })
        );
        assert!(layout.placed.iter().all(|p| p.renamed.is_none()));
    }

    #[test]
    fn duplicate_files_are_all_kept() {
        let nodes = [
            made(file("new", "Clip.mp4", None), 20),
            made(file("old", "Clip.mp4", None), 10),
            made(file("mid", "Clip.mp4", None), 15),
        ];
        let layout = lay_out(&nodes, Rules::Windows);
        let names: Vec<&str> = layout.placed.iter().map(|p| p.local.as_str()).collect();
        assert_eq!(names, ["Clip (3).mp4", "Clip.mp4", "Clip (2).mp4"]);
        // Even the one that keeps its name: by path, Drive could hand over any of them.
        assert!(layout.placed.iter().all(|p| p.route == Some(Route::ById)));
        assert_eq!(layout.placed[1].renamed, None);
        assert_eq!(layout.placed[0].renamed, Some(Renamed::Duplicate));
    }

    #[test]
    fn duplicate_names_dont_depend_on_listing_order() {
        let mut nodes = vec![
            file("b", "x.mp4", None),
            file("c", "x.mp4", None),
            file("a", "x.mp4", None),
            file("d", "X.MP4", None),
        ];
        let first = places(&nodes, Rules::Windows);
        nodes.reverse();
        assert_eq!(places(&nodes, Rules::Windows), first);
        assert_eq!(first["a"], "x.mp4");
        assert_eq!(first["b"], "x (2).mp4");
        assert_eq!(first["d"], "X (4).MP4");
    }

    #[test]
    fn a_new_name_never_takes_an_existing_one() {
        let nodes = [
            made(file("a", "Clip.mp4", None), 1),
            made(file("b", "Clip.mp4", None), 2),
            made(file("c", "clip (2).mp4", None), 3),
        ];
        let p = places(&nodes, Rules::Windows);
        assert_eq!(p["c"], "clip (2).mp4");
        assert_eq!(p["b"], "Clip (3).mp4");
    }

    #[test]
    fn duplicate_folders_keep_their_own_contents() {
        let nodes = [
            made(folder("one", "Day.1", None), 1),
            made(folder("two", "Day.1", None), 2),
            file("f1", "same.mp4", Some(0)),
            file("f2", "same.mp4", Some(1)),
            folder("sub", "Audio", Some(1)),
            file("f3", "mic.wav", Some(4)),
        ];
        let layout = lay_out(&nodes, Rules::Windows);
        let p = places(&nodes, Rules::Windows);
        assert_eq!(p["f1"], "Day.1/same.mp4");
        assert_eq!(p["f2"], "Day.1 (2)/same.mp4");
        assert_eq!(p["f3"], "Day.1 (2)/Audio/mic.wav");
        // Each is copied from its own ID.
        assert_eq!(layout.roots.len(), 3);
        assert_eq!(layout.roots[2].node, Some(1));
        assert_eq!(layout.roots[2].local, "Day.1 (2)");
        assert_eq!(
            layout.placed[5].route,
            Some(Route::Copy {
                root: 2,
                path: "Audio/mic.wav".into()
            })
        );
    }

    #[test]
    fn a_file_and_a_folder_can_clash_too() {
        let nodes = [
            made(file("f", "Day", None), 1),
            made(folder("d", "day", None), 2),
            file("in", "a.mp4", Some(1)),
        ];
        let p = places(&nodes, Rules::Mac);
        assert_eq!(p["f"], "Day");
        assert_eq!(p["in"], "day (2)/a.mp4");
    }

    #[test]
    fn names_windows_refuses() {
        for (name, expected) in [
            ("Take: 1?.mp4", "Take\u{ff1a} 1\u{ff1f}.mp4"),
            ("a/b\\c", "a\u{ff0f}b\u{ff3c}c"),
            ("<\"*|>", "\u{ff1c}\u{ff02}\u{ff0a}\u{ff5c}\u{ff1e}"),
            ("ends with dots...", "ends with dots"),
            ("ends with space ", "ends with space"),
            ("tab\there", "tab_here"),
            ("con", "con_"),
            ("NUL.txt", "NUL_.txt"),
            ("com1.mp4", "com1_.mp4"),
            ("..", "__"),
            // Allowed as they are.
            ("console.mp4", "console.mp4"),
            ("COM10.mp4", "COM10.mp4"),
            (".hidden", ".hidden"),
            ("wide\u{ff1a}already.mp4", "wide\u{ff1a}already.mp4"),
            ("日本語 🎬.mov", "日本語 🎬.mov"),
        ] {
            assert_eq!(allowed_name(name, Rules::Windows), expected, "{name}");
        }
        assert_eq!(allowed_name("Take: 1?.mp4", Rules::Mac), "Take: 1?.mp4");
        assert_eq!(allowed_name("a/b", Rules::Mac), "a\u{ff0f}b");
    }

    #[test]
    fn long_names_keep_their_extension() {
        let long = format!("{}.mp4", "é".repeat(300));
        let win = allowed_name(&long, Rules::Windows);
        assert_eq!(win.encode_utf16().count(), 255);
        assert!(win.ends_with("é.mp4"));
        let mac = allowed_name(&long, Rules::Mac);
        assert!(mac.len() <= 255 && mac.ends_with("é.mp4"));
        // Two of them still end up apart.
        let nodes = [file("a", &long, None), file("b", &long, None)];
        let p = places(&nodes, Rules::Windows);
        assert!(p["b"].ends_with(" (2).mp4") && p["b"].encode_utf16().count() <= 255);
    }

    #[test]
    fn changed_names_can_clash_and_are_fetched_by_id() {
        let nodes = [
            made(file("a", "a:b.mp4", None), 1),
            made(file("b", "a\u{ff1a}b.mp4", None), 2),
            folder("d", "Cam: A", None),
            file("in", "1.mp4", Some(2)),
        ];
        let layout = lay_out(&nodes, Rules::Windows);
        assert_eq!(layout.placed[0].renamed, Some(Renamed::NotAllowed));
        assert_eq!(layout.placed[1].local, "a\u{ff1a}b (2).mp4");
        assert_eq!(layout.placed[1].renamed, Some(Renamed::Duplicate));
        assert_eq!(layout.placed[0].route, Some(Route::ById));
        // The folder's own name is changed, so its contents are copied from its ID.
        assert_eq!(layout.roots[1].local, "Cam\u{ff1a} A");
        assert_eq!(
            layout.placed[3].route,
            Some(Route::Copy {
                root: 1,
                path: "1.mp4".into()
            })
        );
    }

    #[test]
    fn google_docs_and_broken_shortcuts_take_no_names() {
        let doc = Node {
            kind: Kind::Native("Google Doc"),
            ..file("g", "Notes", None)
        };
        let nodes = [doc, file("f", "Notes", None)];
        let layout = lay_out(&nodes, Rules::Windows);
        assert_eq!(layout.placed[1].local, "Notes");
        assert_eq!(layout.placed[1].renamed, None);
        assert_eq!(layout.placed[0].route, None);
    }

    #[test]
    fn rclone_paths() {
        assert_eq!(rclone_name("plain [1].mp4"), "plain [1].mp4");
        assert_eq!(rclone_name("a/b"), "a\u{ff0f}b");
        assert_eq!(rclone_name("a\u{ff0f}b"), "a\u{201b}\u{ff0f}b");
        assert_eq!(rclone_name("line\nbreak"), "line\u{240a}break");
        assert_eq!(rclone_name(".."), "\u{ff0e}\u{ff0e}");
    }

    #[test]
    fn what_still_needs_downloading() {
        let same = Local::File {
            size: 5,
            modified_ms: Some(10_000),
        };
        let never = || panic!("read the file for nothing");
        assert_eq!(compare(5, 0, None, Local::Nothing, never), State::Missing);
        assert_eq!(compare(5, 0, None, Local::InTheWay, never), State::InTheWay);
        assert_eq!(compare(5, 11_500, None, same, never), State::Done);
        assert_eq!(compare(6, 10_000, None, same, never), State::Differs);
        // Same size, another time: only the contents can tell.
        assert_eq!(
            compare(5, 99_000, Some("ABC"), same, || Some("abc".into())),
            State::Done
        );
        assert_eq!(
            compare(5, 99_000, Some("abc"), same, || Some("def".into())),
            State::Differs
        );
        assert_eq!(compare(5, 99_000, Some("abc"), same, || None), State::Differs);
        assert_eq!(
            compare(5, 99_000, None, same, || Some("abc".into())),
            State::Differs
        );
    }
}
