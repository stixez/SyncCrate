//! Mod info from the metadata files mods already ship (offline, no APIs):
//!
//! - Thunderstore / r2modman (`manifest.json` with `version_number`, `icon.png`)
//! - SMAPI for Stardew Valley (`manifest.json` with `UniqueID`)
//! - Minecraft jars: Fabric `fabric.mod.json`, Quilt `quilt.mod.json`, Forge /
//!   NeoForge `META-INF/(neoforge.)mods.toml`, old Forge `mcmod.info`
//! - Paradox games (`descriptor.mod`, `thumbnail.png` / `picture=`)
//! - Mount & Blade II: Bannerlord (`SubModule.xml`)
//! - Sims 4 `.package` files: thumbnail, catalog name (`crate::sims_package`)
//! - RimWorld (`About/About.xml`, `About/Preview.png`)
//! - Project Zomboid (`mod.info`, `poster=`)
//! - Factorio (`info.json`, `thumbnail.png`; zipped or unpacked)
//! - Darkest Dungeon (`project.xml`, `PreviewIconFile`)
//! - XCOM 2 (`<Mod>.XComMod`, `ModPreview.jpg`)
//! - World of Warcraft addons (`<Addon>.toc` `## Title:` etc.)
//!
//! Candidates come from the scanned manifest only (each file's own folder and
//! its parents, plus `.jar` files themselves), never from walking a content
//! folder raw, so exclude rules and content types still decide what's looked at.
//! Every file read here was written by a mod author, i.e. untrusted: sizes are
//! capped before reading, symlinks are skipped, strings are cleaned and
//! capped, and icon paths from a metadata file are plain file names only.
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::path::Path;

const MAX_META_BYTES: u64 = 256 * 1024;
const MAX_ICON_BYTES: u64 = 1024 * 1024;
/// A jar's central directory is read in full by `zip`; skip absurd archives.
const MAX_JAR_BYTES: u64 = 1024 * 1024 * 1024;
pub(crate) const MAX_NAME: usize = 128;
const MAX_VERSION: usize = 64;
const MAX_DESC: usize = 1000;
pub(crate) const MAX_AUTHORS: usize = 10;

#[derive(Debug, Clone, Serialize, PartialEq, Default)]
pub struct ModMeta {
    /// Relative path (forward slashes) of the mod's folder, or of the file
    /// itself for single-file mods (jars). Files under a folder key belong to it.
    pub key: String,
    pub is_file: bool,
    /// "thunderstore" | "smapi" | "fabric" | "quilt" | "forge" | "paradox" | "bannerlord" | "sims4" | "sims3"
    /// | "rimworld" | "zomboid" | "factorio" | "darkest" | "xcom2" | "wow" | "curseforge"
    pub source: String,
    pub id: Option<String>,
    pub name: String,
    pub version: Option<String>,
    pub authors: Vec<String>,
    pub description: Option<String>,
    pub website: Option<String>,
    pub has_icon: bool,
    /// Items inside a Sims 4 package (objects plus CAS swatches); >1 for merged files.
    pub items: Option<u32>,
    /// `name` was made from the file name (so rows don't show both).
    pub derived_name: bool,
    /// Some of this came from CurseForge (`crate::curseforge`): their terms
    /// want the data attributed, so the details panel says so.
    pub curseforge: bool,
    #[serde(skip)]
    pub icon: IconRef,
    /// SMAPI `UpdateKeys` ("Nexus:541", "GitHub:owner/repo"), for update checks.
    #[serde(skip)]
    pub update_keys: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub enum IconRef {
    #[default]
    None,
    /// Relative path (forward slashes) of an image file in the game folder.
    File(String),
    /// An entry inside the jar (or Factorio zip) at `ModMeta::key`.
    JarEntry(String),
    /// A thumbnail resource inside the Sims 4 package at `ModMeta::key`.
    Package(crate::sims_package::ResourceRef),
    /// A CurseForge logo (https). Fetched when a row shows it and handed over
    /// as a `data:` URL like the others (the webview's CSP blocks remote
    /// images); the bytes live only in memory, since CurseForge's terms
    /// forbid storing their data.
    Remote(String),
}

// ---------------------------------------------------------------------------
// String hygiene

pub(crate) fn clean(s: &str, max: usize) -> Option<String> {
    let s: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let s: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let s: String = s.chars().take(max).collect();
    (!s.is_empty()).then_some(s)
}

/// Mod descriptions keep their paragraphs, but lose other control characters.
pub(crate) fn clean_desc(s: &str) -> Option<String> {
    let s: String = s.chars().filter(|c| *c == '\n' || !c.is_control()).collect();
    let s: String = s.trim().chars().take(MAX_DESC).collect();
    (!s.is_empty()).then_some(s)
}

/// Placeholders a build tool never filled in (`${file.jarVersion}`).
fn is_placeholder(s: &str) -> bool {
    s.contains("${")
}

fn clean_version(s: &str) -> Option<String> {
    let v = clean(s, MAX_VERSION)?;
    (!is_placeholder(&v)).then_some(v)
}

pub(crate) fn clean_url(s: &str) -> Option<String> {
    let s = s.trim();
    let lower = s.to_ascii_lowercase();
    // https only: these come from mod files (a friend's, via sync) and open
    // in the browser on one click.
    let ok = lower.starts_with("https://") && s.len() <= 300 && !s.chars().any(|c| c.is_whitespace() || c.is_control());
    ok.then(|| s.to_string())
}

/// An icon path taken from a metadata file: a single plain file name with an
/// image extension, or `None`.
fn plain_image_name(name: &str) -> Option<String> {
    let n = name.trim();
    let lower = n.to_ascii_lowercase();
    let is_image = lower.ends_with(".png") || lower.ends_with(".jpg") || lower.ends_with(".jpeg");
    (is_image && !n.is_empty() && !n.contains(['/', '\\', ':']) && n != "." && n != "..").then(|| n.to_string())
}

fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn authors_from(v: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    match v {
        Some(Value::String(s)) => out.extend(s.split(',').filter_map(|a| clean(a, 64))),
        Some(Value::Array(items)) => {
            for it in items {
                let name = match it {
                    Value::String(s) => Some(s.as_str()),
                    Value::Object(_) => str_of(it, "name"),
                    _ => None,
                };
                out.extend(name.and_then(|n| clean(n, 64)));
            }
        }
        Some(Value::Object(map)) => out.extend(map.keys().filter_map(|k| clean(k, 64))),
        _ => {}
    }
    out.truncate(MAX_AUTHORS);
    out
}

/// SMAPI and some Thunderstore manifests are JSON with comments, trailing
/// commas and a BOM, which `serde_json` rejects. Strip those outside strings.
pub fn relaxed_json(text: &str) -> Option<Value> {
    let text = text.trim_start_matches('\u{feff}');
    if let Ok(v) = serde_json::from_str(text) {
        return Some(v);
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let (mut i, mut in_str) = (0, false);
    while i < chars.len() {
        let c = chars[i];
        if in_str {
            out.push(c);
            if c == '\\' && i + 1 < chars.len() {
                out.push(chars[i + 1]);
                i += 1;
            } else if c == '"' {
                in_str = false;
            }
        } else if c == '"' {
            in_str = true;
            out.push(c);
        } else if c == '/' && chars.get(i + 1) == Some(&'/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i += 2;
            continue;
        } else if c == ',' {
            // Drop a trailing comma before `}` / `]`.
            let next = chars[i + 1..].iter().find(|c| !c.is_whitespace());
            if !matches!(next, Some('}') | Some(']')) {
                out.push(c);
            }
        } else {
            out.push(c);
        }
        i += 1;
    }
    serde_json::from_str(&out).ok()
}

// ---------------------------------------------------------------------------
// Parsers (pure; `dir_name` is the mod folder's own name)

/// `manifest.json` is used by both Thunderstore packages and SMAPI mods.
pub fn parse_manifest_json(text: &str, dir_name: &str) -> Option<ModMeta> {
    let v = relaxed_json(text)?;
    if str_of(&v, "UniqueID").is_some() || str_of(&v, "Name").is_some() {
        return Some(ModMeta {
            source: "smapi".into(),
            id: str_of(&v, "UniqueID").and_then(|s| clean(s, MAX_NAME)),
            name: str_of(&v, "Name").and_then(|s| clean(s, MAX_NAME))?,
            version: str_of(&v, "Version").and_then(clean_version),
            authors: authors_from(v.get("Author")),
            description: str_of(&v, "Description").and_then(clean_desc),
            update_keys: v
                .get("UpdateKeys")
                .and_then(Value::as_array)
                .map(|keys| keys.iter().filter_map(Value::as_str).filter_map(|k| clean(k, 128)).take(10).collect())
                .unwrap_or_default(),
            ..Default::default()
        });
    }
    let name = str_of(&v, "name")?;
    str_of(&v, "version_number")?;
    // Thunderstore installs into `Author-Name`; the manifest itself has no author.
    let author = dir_name
        .split_once('-')
        .filter(|(a, n)| !a.is_empty() && n.replace('_', " ").eq_ignore_ascii_case(&name.replace('_', " ")))
        .and_then(|(a, _)| clean(a, 64));
    Some(ModMeta {
        source: "thunderstore".into(),
        id: Some(format!("{}{}", author.as_deref().map(|a| format!("{a}-")).unwrap_or_default(), name)).and_then(|s| clean(&s, MAX_NAME)),
        name: clean(&name.replace('_', " "), MAX_NAME)?,
        version: str_of(&v, "version_number").and_then(clean_version),
        authors: author.into_iter().collect(),
        description: str_of(&v, "description").and_then(clean_desc),
        website: str_of(&v, "website_url").and_then(clean_url),
        ..Default::default()
    })
}

/// Returns the metadata and the icon entry path inside the jar, if any.
pub fn parse_fabric(text: &str) -> Option<(ModMeta, Option<String>)> {
    let v = relaxed_json(text)?;
    let id = str_of(&v, "id")?;
    let icon = match v.get("icon") {
        Some(Value::String(s)) => Some(s.clone()),
        // A size → path map: take the largest size.
        Some(Value::Object(m)) => m.iter().filter_map(|(k, p)| Some((k.parse::<u32>().ok()?, p.as_str()?))).max_by_key(|(k, _)| *k).map(|(_, p)| p.to_string()),
        _ => None,
    };
    let meta = ModMeta {
        source: "fabric".into(),
        id: clean(id, MAX_NAME),
        name: str_of(&v, "name").and_then(|s| clean(s, MAX_NAME)).or_else(|| clean(id, MAX_NAME))?,
        version: str_of(&v, "version").and_then(clean_version),
        authors: authors_from(v.get("authors")),
        description: str_of(&v, "description").and_then(clean_desc),
        website: v.get("contact").and_then(|c| str_of(c, "homepage")).and_then(clean_url),
        ..Default::default()
    };
    Some((meta, icon))
}

pub fn parse_quilt(text: &str) -> Option<(ModMeta, Option<String>)> {
    let v = relaxed_json(text)?;
    let ql = v.get("quilt_loader")?;
    let id = str_of(ql, "id")?;
    let md = ql.get("metadata").cloned().unwrap_or(Value::Null);
    let icon = match md.get("icon") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Object(m)) => m.iter().filter_map(|(k, p)| Some((k.parse::<u32>().ok()?, p.as_str()?))).max_by_key(|(k, _)| *k).map(|(_, p)| p.to_string()),
        _ => None,
    };
    let meta = ModMeta {
        source: "quilt".into(),
        id: clean(id, MAX_NAME),
        name: str_of(&md, "name").and_then(|s| clean(s, MAX_NAME)).or_else(|| clean(id, MAX_NAME))?,
        version: str_of(ql, "version").and_then(clean_version),
        authors: authors_from(md.get("contributors")),
        description: str_of(&md, "description").and_then(clean_desc),
        website: md.get("contact").and_then(|c| str_of(c, "homepage")).and_then(clean_url),
        ..Default::default()
    };
    Some((meta, icon))
}

/// Just enough TOML for Forge's `mods.toml`: top-level keys and the first
/// `[[mods]]` table; basic, literal and `'''`/`"""` multi-line strings.
fn toml_tables(text: &str) -> (HashMap<String, String>, HashMap<String, String>) {
    let (mut top, mut first_mod) = (HashMap::new(), HashMap::new());
    // 0 = top level, 1 = first [[mods]], 2 = anything after
    let mut section = 0;
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let t = line.trim();
        if t.starts_with('[') {
            section = match (section, t) {
                (0, "[[mods]]") => 1,
                _ => 2,
            };
            continue;
        }
        let Some((k, rest)) = t.split_once('=') else { continue };
        let key = k.trim().to_string();
        let rest = rest.trim();
        let value = if let Some(q) = ["'''", "\"\"\""].into_iter().find(|q| rest.starts_with(q)) {
            let mut body = rest[3..].to_string();
            if let Some(end) = body.find(q) {
                body.truncate(end);
            } else {
                for l in lines.by_ref() {
                    if let Some(end) = l.find(q) {
                        body.push('\n');
                        body.push_str(&l[..end]);
                        break;
                    }
                    body.push('\n');
                    body.push_str(l);
                }
            }
            body
        } else if let Some(r) = rest.strip_prefix('"') {
            let mut out = String::new();
            let mut chars = r.chars();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => match chars.next() {
                        Some('n') => out.push('\n'),
                        Some(o) => out.push(o),
                        None => {}
                    },
                    '"' => break,
                    c => out.push(c),
                }
            }
            out
        } else if let Some(r) = rest.strip_prefix('\'') {
            r.split('\'').next().unwrap_or_default().to_string()
        } else {
            continue;
        };
        match section {
            0 => { top.entry(key).or_insert(value); }
            1 => { first_mod.entry(key).or_insert(value); }
            _ => {}
        }
    }
    (top, first_mod)
}

/// `impl_version` is `Implementation-Version` from the jar's MANIFEST.MF,
/// used when mods.toml says `${file.jarVersion}`.
pub fn parse_mods_toml(text: &str, impl_version: Option<&str>) -> Option<(ModMeta, Option<String>)> {
    let (top, m) = toml_tables(text);
    let id = m.get("modId")?;
    let version = m.get("version").and_then(|v| clean_version(v)).or_else(|| impl_version.and_then(clean_version));
    let icon = m.get("logoFile").or_else(|| top.get("logoFile")).cloned();
    let meta = ModMeta {
        source: "forge".into(),
        id: clean(id, MAX_NAME),
        name: m.get("displayName").and_then(|s| clean(s, MAX_NAME)).or_else(|| clean(id, MAX_NAME))?,
        version,
        authors: m.get("authors").or_else(|| top.get("authors")).map(|a| authors_from(Some(&Value::String(a.clone())))).unwrap_or_default(),
        description: m.get("description").and_then(|d| clean_desc(d)),
        website: m.get("displayURL").or_else(|| top.get("displayURL")).and_then(|u| clean_url(u)),
        ..Default::default()
    };
    Some((meta, icon))
}

/// Pre-1.13 Forge: a JSON array (or `{"modList": [...]}`) of mods; the first wins.
pub fn parse_mcmod_info(text: &str) -> Option<(ModMeta, Option<String>)> {
    let v = relaxed_json(text)?;
    let first = match &v {
        Value::Array(a) => a.first()?.clone(),
        Value::Object(_) => v.get("modList")?.as_array()?.first()?.clone(),
        _ => return None,
    };
    let id = str_of(&first, "modid")?;
    let meta = ModMeta {
        source: "forge".into(),
        id: clean(id, MAX_NAME),
        name: str_of(&first, "name").and_then(|s| clean(s, MAX_NAME)).or_else(|| clean(id, MAX_NAME))?,
        version: str_of(&first, "version").and_then(clean_version),
        authors: authors_from(first.get("authorList").or_else(|| first.get("authors"))),
        description: str_of(&first, "description").and_then(clean_desc),
        website: str_of(&first, "url").and_then(clean_url),
        ..Default::default()
    };
    Some((meta, str_of(&first, "logoFile").map(str::to_string)))
}

/// Paradox `descriptor.mod`: `key="value"` lines (plus `tags={...}` blocks,
/// ignored). Returns the icon file name (`picture=`, else `thumbnail.png`).
pub fn parse_paradox_descriptor(text: &str) -> Option<(ModMeta, Option<String>)> {
    let mut kv: HashMap<String, String> = HashMap::new();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        let v = v.trim();
        let v = v.strip_prefix('"').map(|s| s.split('"').next().unwrap_or_default()).unwrap_or(v);
        kv.entry(k.trim().to_string()).or_insert_with(|| v.to_string());
    }
    let meta = ModMeta {
        source: "paradox".into(),
        id: kv.get("remote_file_id").filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).cloned(),
        name: kv.get("name").and_then(|s| clean(s, MAX_NAME))?,
        version: kv.get("version").and_then(|s| clean_version(s)),
        website: kv
            .get("remote_file_id")
            .filter(|s| !s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit()))
            .map(|id| format!("https://steamcommunity.com/sharedfiles/filedetails/?id={id}")),
        ..Default::default()
    };
    let icon = kv.get("picture").and_then(|p| plain_image_name(p));
    Some((meta, icon))
}

fn xml_attr_of(text: &str, tag: &str) -> Option<String> {
    let start = text.find(&format!("<{tag} "))?;
    let rest = &text[start..];
    let rest = &rest[..rest.find('>')?];
    let v = rest.split_once("value=")?.1.trim_start();
    let quote = v.chars().next().filter(|c| *c == '"' || *c == '\'')?;
    let v = &v[1..];
    let v = &v[..v.find(quote)?];
    Some(v.replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'"))
}

/// Bannerlord `SubModule.xml`: the module's own `<Name value=".."/>` etc.
/// come before the `<SubModules>` list, so the first match is the module.
pub fn parse_bannerlord(text: &str) -> Option<ModMeta> {
    let head = text.split("<SubModules").next().unwrap_or(text);
    Some(ModMeta {
        source: "bannerlord".into(),
        id: xml_attr_of(head, "Id").and_then(|s| clean(&s, MAX_NAME)),
        name: xml_attr_of(head, "Name").and_then(|s| clean(&s, MAX_NAME))?,
        version: xml_attr_of(head, "Version").and_then(|s| clean_version(&s)),
        ..Default::default()
    })
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

/// Text of the first `<tag>` element (no attributes needed), CDATA or escaped.
fn xml_text(text: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}");
    let mut from = 0;
    let start = loop {
        let i = from + text[from..].find(&open)?;
        let after = &text[i + open.len()..];
        // `<name>` but not `<nameSpace>`.
        if after.starts_with('>') || after.starts_with(' ') {
            break i + open.len() + after.find('>')? + 1;
        }
        from = i + open.len();
    };
    let body = &text[start..];
    let body = &body[..body.find(&format!("</{tag}>"))?];
    let body = body.trim();
    Some(match body.strip_prefix("<![CDATA[").and_then(|b| b.strip_suffix("]]>")) {
        Some(raw) => raw.to_string(),
        None => xml_unescape(body),
    })
}

/// `text` without `<tag ...>...</tag>` blocks (dependency lists repeat
/// `<name>`-like elements of other mods).
fn without_blocks(text: &str, tags: &[&str]) -> String {
    let mut out = text.to_string();
    for tag in tags {
        while let Some(i) = out.find(&format!("<{tag}>")) {
            let close = format!("</{tag}>");
            let Some(j) = out[i..].find(&close) else { break };
            out.replace_range(i..i + j + close.len(), "");
        }
    }
    out
}

/// Steam Workshop page for an id taken from a mod file (digits only).
fn workshop_url(id: &str) -> Option<String> {
    let id = id.trim();
    (!id.is_empty() && id.len() <= 20 && id != "0" && id.bytes().all(|b| b.is_ascii_digit()))
        .then(|| format!("https://steamcommunity.com/sharedfiles/filedetails/?id={id}"))
}

/// RimWorld `About/About.xml`.
pub fn parse_rimworld(text: &str) -> Option<ModMeta> {
    let t = without_blocks(text, &["modDependencies", "modDependenciesByVersion", "loadAfter", "loadBefore", "incompatibleWith", "descriptionsByVersion"]);
    let authors = match xml_text(&t, "author") {
        Some(a) => authors_from(Some(&Value::String(a))),
        None => xml_text(&t, "authors")
            .map(|block| block.split("<li>").skip(1).filter_map(|li| li.split("</li>").next()).filter_map(|a| clean(&xml_unescape(a), 64)).take(MAX_AUTHORS).collect())
            .unwrap_or_default(),
    };
    Some(ModMeta {
        source: "rimworld".into(),
        id: xml_text(&t, "packageId").and_then(|s| clean(&s, MAX_NAME)),
        name: xml_text(&t, "name").and_then(|s| clean(&s, MAX_NAME))?,
        version: xml_text(&t, "modVersion").and_then(|s| clean_version(&s)),
        authors,
        description: xml_text(&t, "description").and_then(|s| clean_desc(&s)),
        website: xml_text(&t, "url").and_then(|s| clean_url(&s)),
        ..Default::default()
    })
}

/// Project Zomboid `mod.info`: `key=value` lines. Returns the poster file name.
pub fn parse_zomboid(text: &str) -> Option<(ModMeta, Option<String>)> {
    let mut kv: HashMap<String, String> = HashMap::new();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        kv.entry(k.trim().to_ascii_lowercase()).or_insert_with(|| v.trim().to_string());
    }
    let meta = ModMeta {
        source: "zomboid".into(),
        id: kv.get("id").and_then(|s| clean(s, MAX_NAME)),
        name: kv.get("name").and_then(|s| clean(s, MAX_NAME))?,
        version: kv.get("modversion").and_then(|s| clean_version(s)),
        authors: kv.get("author").map(|a| authors_from(Some(&Value::String(a.clone())))).unwrap_or_default(),
        description: kv.get("description").and_then(|s| clean_desc(&s.replace("<LINE>", "\n"))),
        website: kv.get("url").and_then(|s| clean_url(s)),
        ..Default::default()
    };
    Some((meta, kv.get("poster").and_then(|p| plain_image_name(p))))
}

/// Factorio `info.json`; `factorio_version` tells it apart from other info.json files.
pub fn parse_factorio(text: &str) -> Option<ModMeta> {
    let v = relaxed_json(text)?;
    str_of(&v, "factorio_version")?;
    let id = str_of(&v, "name")?;
    let portal = (id.len() <= 100 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b' '))
        .then(|| format!("https://mods.factorio.com/mod/{}", id.replace(' ', "%20")));
    Some(ModMeta {
        source: "factorio".into(),
        id: clean(id, MAX_NAME),
        name: str_of(&v, "title").and_then(|s| clean(s, MAX_NAME)).or_else(|| clean(id, MAX_NAME))?,
        version: str_of(&v, "version").and_then(clean_version),
        authors: authors_from(v.get("author")),
        description: str_of(&v, "description").and_then(clean_desc),
        website: str_of(&v, "homepage").and_then(clean_url).or(portal),
        ..Default::default()
    })
}

/// Darkest Dungeon `project.xml` (the Workshop uploader's file).
pub fn parse_darkest(text: &str) -> Option<(ModMeta, Option<String>)> {
    let meta = ModMeta {
        source: "darkest".into(),
        id: xml_text(text, "PublishedFileId").filter(|s| workshop_url(s).is_some()),
        name: xml_text(text, "Title").and_then(|s| clean(&s, MAX_NAME))?,
        description: xml_text(text, "ItemDescription").and_then(|s| clean_desc(&s)),
        website: xml_text(text, "PublishedFileId").and_then(|s| workshop_url(&s)),
        ..Default::default()
    };
    Some((meta, xml_text(text, "PreviewIconFile").and_then(|p| plain_image_name(&p))))
}

/// XCOM 2 `<Mod>.XComMod`: an ini with `[mod]` keys.
pub fn parse_xcom2(text: &str) -> Option<ModMeta> {
    let mut kv: HashMap<String, String> = HashMap::new();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        kv.entry(k.trim().to_ascii_lowercase()).or_insert_with(|| v.trim().trim_matches('"').to_string());
    }
    Some(ModMeta {
        source: "xcom2".into(),
        id: kv.get("publishedfileid").filter(|s| workshop_url(s).is_some()).cloned(),
        name: kv.get("title").and_then(|s| clean(s, MAX_NAME))?,
        description: kv.get("description").and_then(|s| clean_desc(&s.replace("\\n", "\n"))),
        website: kv.get("publishedfileid").and_then(|s| workshop_url(s)),
        ..Default::default()
    })
}

/// WoW's UI escapes in addon titles: `|cAARRGGBB` colours, `|r`, `|T...|t` textures.
fn strip_wow_escapes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '|' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some('c') | Some('C') => {
                chars.next();
                for _ in 0..8 {
                    chars.next_if(|c| c.is_ascii_hexdigit());
                }
            }
            Some('r') | Some('R') => {
                chars.next();
            }
            Some('T') | Some('A') => {
                // Texture / atlas: skip to the closing |t / |a.
                while let Some(c) = chars.next() {
                    if c == '|' && matches!(chars.peek(), Some('t') | Some('a')) {
                        chars.next();
                        break;
                    }
                }
            }
            Some('|') => {
                chars.next();
                out.push('|');
            }
            _ => out.push(c),
        }
    }
    out
}

/// WoW addon `.toc`: `## Key: value` lines.
pub fn parse_wow_toc(text: &str) -> Option<ModMeta> {
    let mut kv: HashMap<String, String> = HashMap::new();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let Some(rest) = line.strip_prefix("##") else { continue };
        let Some((k, v)) = rest.split_once(':') else { continue };
        kv.entry(k.trim().to_ascii_lowercase()).or_insert_with(|| v.trim().to_string());
    }
    let field = |k: &str| kv.get(k).map(|v| strip_wow_escapes(v));
    // Packagers leave `@project-version@` when building from source.
    let version = field("version").filter(|v| !v.contains('@')).and_then(|v| clean_version(&v));
    Some(ModMeta {
        source: "wow".into(),
        name: field("title").and_then(|s| clean(&s, MAX_NAME))?,
        version,
        authors: field("author").map(|a| authors_from(Some(&Value::String(a)))).unwrap_or_default(),
        description: field("notes").and_then(|s| clean_desc(&s)),
        website: field("x-website").and_then(|s| clean_url(&s)),
        ..Default::default()
    })
}

/// Item descriptions in Sims 4 CC often carry the game's `<font>` markup.
fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    out
}

/// Sims 4 CC files are usually named `[Creator] Item.package` or
/// `(Creator) Item.package`: the tag is the author and the rest, with
/// underscores as spaces, the name. Returns (name, author).
pub fn sims_name_from_file(file_name: &str) -> (String, Option<String>) {
    let mut stem = file_name;
    if stem.to_ascii_lowercase().ends_with(".disabled") {
        stem = &stem[..stem.len() - ".disabled".len()];
    }
    if stem.to_ascii_lowercase().ends_with(".package") {
        stem = &stem[..stem.len() - ".package".len()];
    }
    let (mut author, mut rest) = (None, stem);
    for (open, close) in [('[', ']'), ('(', ')')] {
        if let Some(inner) = stem.strip_prefix(open) {
            if let Some((tag, after)) = inner.split_once(close) {
                author = clean(tag, 64);
                rest = after;
            }
            break;
        }
    }
    let name = rest.replace('_', " ");
    let name = name.trim_start_matches(|c: char| c == '-' || c == '.' || c.is_whitespace());
    let name = clean(name, MAX_NAME).or_else(|| clean(&stem.replace('_', " "), MAX_NAME)).unwrap_or_else(|| file_name.to_string());
    (name, author)
}

pub fn sims_meta(rel: &str, info: crate::sims_package::PackageInfo) -> ModMeta {
    let file_name = rel.rsplit('/').next().unwrap_or(rel);
    let (file_derived, tag_author) = sims_name_from_file(file_name);
    let object_name = info.object_name.as_deref().map(strip_tags).and_then(|n| clean(&n, MAX_NAME));
    let mut description = info.object_desc.as_deref().map(strip_tags).and_then(|d| clean_desc(&d));
    // Many objects describe themselves only as "by Creator": that's the author.
    let by_author = description
        .as_deref()
        .and_then(|d| d.strip_prefix("by ").or_else(|| d.strip_prefix("By ")))
        .filter(|who| who.len() <= 64 && !who.contains('\n'))
        .and_then(|who| clean(who, 64));
    if by_author.is_some() || (description.is_some() && description == object_name) {
        description = None;
    }
    let derived_name = object_name.is_none();
    ModMeta {
        key: rel.to_string(),
        is_file: true,
        source: if info.sims3 { "sims3" } else { "sims4" }.into(),
        name: object_name.unwrap_or(file_derived),
        authors: tag_author.or(by_author).into_iter().collect(),
        description,
        items: Some(info.items),
        derived_name,
        has_icon: info.thumbnail.is_some(),
        icon: info.thumbnail.map(IconRef::Package).unwrap_or_default(),
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// Extraction

/// A regular file (not a symlink) no bigger than `max`.
fn small_regular_file(path: &Path, max: u64) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file() && m.len() <= max)
}

fn read_small(path: &Path) -> Option<String> {
    if !small_regular_file(path, MAX_META_BYTES) {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn zip_entry(archive: &mut zip::ZipArchive<std::fs::File>, name: &str, max: u64) -> Option<Vec<u8>> {
    let entry = archive.by_name(name).ok()?;
    if entry.size() > max {
        return None;
    }
    let mut buf = Vec::with_capacity(entry.size() as usize);
    entry.take(max).read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// Entries we accept in an archive from a friend. `ZipArchive::new` loads the
/// whole central directory into memory, so a crafted zip64 with millions of
/// entries could exhaust RAM just by opening the Content page.
const MAX_ZIP_ENTRIES: u64 = 100_000;

/// Entry count from the end-of-central-directory record (zip64 aware), read
/// without parsing the directory. None = not a readable zip.
pub(crate) fn zip_entry_count(file: &mut std::fs::File) -> Option<u64> {
    use std::io::{Seek, SeekFrom};
    let len = file.seek(SeekFrom::End(0)).ok()?;
    let tail_len = len.min(22 + 65_535 + 20);
    file.seek(SeekFrom::Start(len - tail_len)).ok()?;
    let mut tail = vec![0u8; tail_len as usize];
    file.read_exact(&mut tail).ok()?;
    let eocd = (0..tail.len().saturating_sub(21)).rev().find(|&i| tail[i..i + 4] == [0x50, 0x4b, 0x05, 0x06])?;
    let entries = u16::from_le_bytes([tail[eocd + 10], tail[eocd + 11]]) as u64;
    if entries != 0xFFFF {
        return Some(entries);
    }
    // Zip64: the locator sits right before the EOCD and points at the record.
    let loc = eocd.checked_sub(20)?;
    if tail[loc..loc + 4] != [0x50, 0x4b, 0x06, 0x07] {
        return None;
    }
    let rec = u64::from_le_bytes(tail[loc + 8..loc + 16].try_into().ok()?);
    file.seek(SeekFrom::Start(rec)).ok()?;
    let mut hdr = [0u8; 40];
    file.read_exact(&mut hdr).ok()?;
    if hdr[..4] != [0x50, 0x4b, 0x06, 0x06] {
        return None;
    }
    Some(u64::from_le_bytes(hdr[32..40].try_into().ok()?))
}

/// Open an archive only if its directory is a sane size.
pub(crate) fn open_bounded_zip(path: &Path, max_bytes: u64) -> Option<zip::ZipArchive<std::fs::File>> {
    if !small_regular_file(path, max_bytes) {
        return None;
    }
    let mut file = std::fs::File::open(path).ok()?;
    if zip_entry_count(&mut file)? > MAX_ZIP_ENTRIES {
        return None;
    }
    use std::io::{Seek, SeekFrom};
    file.seek(SeekFrom::Start(0)).ok()?;
    zip::ZipArchive::new(file).ok()
}

fn read_jar(path: &Path) -> Option<(ModMeta, Option<String>)> {
    let mut zip = open_bounded_zip(path, MAX_JAR_BYTES)?;
    let text = |zip: &mut zip::ZipArchive<std::fs::File>, name: &str| zip_entry(zip, name, MAX_META_BYTES).map(|b| String::from_utf8_lossy(&b).into_owned());
    if let Some(t) = text(&mut zip, "fabric.mod.json") {
        if let Some(r) = parse_fabric(&t) {
            return Some(r);
        }
    }
    if let Some(t) = text(&mut zip, "quilt.mod.json") {
        if let Some(r) = parse_quilt(&t) {
            return Some(r);
        }
    }
    for toml_name in ["META-INF/neoforge.mods.toml", "META-INF/mods.toml"] {
        if let Some(t) = text(&mut zip, toml_name) {
            let impl_version = text(&mut zip, "META-INF/MANIFEST.MF").and_then(|mf| {
                mf.lines().find_map(|l| l.strip_prefix("Implementation-Version:").map(|v| v.trim().to_string()))
            });
            if let Some(r) = parse_mods_toml(&t, impl_version.as_deref()) {
                return Some(r);
            }
        }
    }
    text(&mut zip, "mcmod.info").and_then(|t| parse_mcmod_info(&t))
}

pub(crate) fn is_package(rel: &str) -> bool {
    let l = rel.to_ascii_lowercase();
    l.ends_with(".package") || l.ends_with(".package.disabled")
}

/// Package results by path, kept while the file's size and date are the same:
/// a Sims 4 Mods folder can hold 20k+ packages, and a rescan shouldn't mean
/// reading every index again.
type PackageCache = HashMap<std::path::PathBuf, (u64, Option<std::time::SystemTime>, Option<crate::sims_package::PackageInfo>)>;
static PACKAGES: std::sync::Mutex<Option<PackageCache>> = std::sync::Mutex::new(None);

fn read_package_cached(path: &Path) -> Option<crate::sims_package::PackageInfo> {
    let md = std::fs::symlink_metadata(path).ok().filter(|m| m.file_type().is_file())?;
    let (len, modified) = (md.len(), md.modified().ok());
    if let Some((l, m, info)) = PACKAGES.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|c| c.get(path)) {
        if *l == len && *m == modified {
            return info.clone();
        }
    }
    let info = std::fs::File::open(path).ok().and_then(|mut f| crate::sims_package::read_package(&mut f, len, MAX_ICON_BYTES as u32));
    PACKAGES.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(path.to_path_buf(), (len, modified, info.clone()));
    info
}

/// A Sims 4 package's CC ids (`sims_tray`), through the same cache.
pub(crate) fn package_cc_ids(path: &Path) -> std::sync::Arc<[u64]> {
    read_package_cached(path).map(|i| i.cc_ids).unwrap_or_default()
}

fn is_jar(rel: &str) -> bool {
    let l = rel.to_ascii_lowercase();
    l.ends_with(".jar") || l.ends_with(".jar.disabled")
}

fn dir_name(rel_dir: &str) -> &str {
    rel_dir.rsplit('/').next().unwrap_or(rel_dir)
}

/// `named` holds the scanned `.XComMod` / `.toc` file names in this folder:
/// their names vary per mod, so they come from the manifest, not a guess.
fn probe_dir(base: &str, rel_dir: &str, named: &[String]) -> Option<ModMeta> {
    let dir = crate::utils::safe_join(base, rel_dir).ok()?;
    probe_abs(&dir, rel_dir, named)
}

/// A Workshop item's name from its own mod info: the item folder itself
/// (RimWorld `About/About.xml`, Paradox `descriptor.mod`, …) or, for
/// Project Zomboid, the first mod in its `mods` folder.
pub fn workshop_item_name(dir: &Path) -> Option<String> {
    if let Some(meta) = probe_abs(dir, "", &[]) {
        return Some(meta.name);
    }
    let mut subs: Vec<std::path::PathBuf> = std::fs::read_dir(dir.join("mods")).ok()?.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()).collect();
    subs.sort();
    subs.iter().find_map(|d| probe_abs(d, "", &[])).map(|m| m.name)
}

fn probe_abs(dir: &Path, rel_dir: &str, named: &[String]) -> Option<ModMeta> {
    let dir = dir.to_path_buf();
    let with = |mut meta: ModMeta, icon: Option<String>| {
        meta.key = rel_dir.to_string();
        if let Some(icon) = icon.filter(|i| small_regular_file(&dir.join(i), MAX_ICON_BYTES)) {
            meta.icon = IconRef::File(format!("{rel_dir}/{icon}"));
            meta.has_icon = true;
        }
        meta
    };
    if let Some(t) = read_small(&dir.join("manifest.json")) {
        if let Some(meta) = parse_manifest_json(&t, dir_name(rel_dir)) {
            let icon = (meta.source == "thunderstore").then(|| "icon.png".to_string());
            return Some(with(meta, icon));
        }
    }
    if let Some(t) = read_small(&dir.join("descriptor.mod")) {
        if let Some((meta, icon)) = parse_paradox_descriptor(&t) {
            return Some(with(meta, icon.or_else(|| Some("thumbnail.png".into()))));
        }
    }
    if let Some(t) = read_small(&dir.join("SubModule.xml")) {
        if let Some(meta) = parse_bannerlord(&t) {
            return Some(with(meta, None));
        }
    }
    if let Some(t) = read_small(&dir.join("About").join("About.xml")) {
        if let Some(mut meta) = parse_rimworld(&t) {
            if meta.website.is_none() {
                meta.website = read_small(&dir.join("About").join("PublishedFileId.txt")).and_then(|id| workshop_url(&id));
            }
            return Some(with(meta, Some("About/Preview.png".into())));
        }
    }
    if let Some(t) = read_small(&dir.join("mod.info")) {
        if let Some((meta, poster)) = parse_zomboid(&t) {
            return Some(with(meta, poster.or_else(|| Some("poster.png".into()))));
        }
    }
    if let Some(t) = read_small(&dir.join("info.json")) {
        if let Some(meta) = parse_factorio(&t) {
            return Some(with(meta, Some("thumbnail.png".into())));
        }
    }
    if let Some(t) = read_small(&dir.join("project.xml")) {
        if let Some((meta, icon)) = parse_darkest(&t) {
            return Some(with(meta, icon));
        }
    }
    for file in named {
        let lower = file.to_ascii_lowercase();
        let Some(t) = read_small(&dir.join(file)) else { continue };
        if lower.ends_with(".xcommod") {
            if let Some(meta) = parse_xcom2(&t) {
                return Some(with(meta, Some("ModPreview.jpg".into())));
            }
        } else if lower.ends_with(".toc") {
            // An addon's own toc is named after its folder (`Foo.toc`, or
            // `Foo_Mainline.toc` / `Foo-Classic.toc` per client).
            let stem = &file[..file.len() - 4];
            let folder = dir_name(rel_dir);
            let own = stem.eq_ignore_ascii_case(folder)
                || stem.get(..folder.len()).is_some_and(|p| p.eq_ignore_ascii_case(folder)) && matches!(stem.as_bytes().get(folder.len()), Some(b'_') | Some(b'-'));
            if own {
                if let Some(meta) = parse_wow_toc(&t) {
                    return Some(with(meta, None));
                }
            }
        }
    }
    None
}

/// Factorio's zipped mods hold one top folder with `info.json` and maybe
/// `thumbnail.png`. Returns the metadata and the thumbnail's entry path.
fn read_factorio_zip(path: &Path) -> Option<(ModMeta, Option<String>)> {
    let mut zip = open_bounded_zip(path, MAX_JAR_BYTES)?;
    let names: Vec<String> = zip.file_names().map(str::to_string).collect();
    let info = names.iter().find(|n| n.ends_with("/info.json") && n.matches('/').count() == 1)?.clone();
    let top = &info[..info.len() - "info.json".len()];
    let bytes = zip_entry(&mut zip, &info, MAX_META_BYTES)?;
    let meta = parse_factorio(&String::from_utf8_lossy(&bytes))?;
    let thumb = format!("{top}thumbnail.png");
    Some((meta, names.contains(&thumb).then_some(thumb)))
}

/// Metadata for everything in `files` (relative paths from the scanned
/// manifest), rooted at `base`.
pub fn extract(base: &str, files: &[String]) -> Vec<ModMeta> {
    let mut dirs = BTreeSet::new();
    let mut jars = Vec::new();
    let mut zips = Vec::new();
    let mut packages = Vec::new();
    let mut named: HashMap<&str, Vec<String>> = HashMap::new();
    for f in files {
        let lower = f.to_ascii_lowercase();
        if is_jar(f) {
            jars.push(f.clone());
        } else if is_package(f) {
            packages.push(f);
        } else if lower.ends_with(".zip") {
            zips.push(f);
        } else if lower.ends_with(".xcommod") || lower.ends_with(".toc") {
            if let Some((dir, name)) = f.rsplit_once('/') {
                named.entry(dir).or_default().push(name.to_string());
            }
        }
        let mut d = f.as_str();
        while let Some((parent, _)) = d.rsplit_once('/') {
            if !dirs.insert(parent.to_string()) {
                break; // this parent and everything above it is already queued
            }
            d = parent;
        }
    }
    let mut out: Vec<ModMeta> = dirs.iter().filter_map(|d| probe_dir(base, d, named.get(d.as_str()).map(Vec::as_slice).unwrap_or_default())).collect();
    for rel in jars {
        let Ok(path) = crate::utils::safe_join(base, &rel) else { continue };
        if let Some((mut meta, icon)) = read_jar(&path) {
            meta.key = rel.clone();
            meta.is_file = true;
            if let Some(icon) = icon.filter(|i| !i.is_empty() && i.len() <= 256) {
                meta.icon = IconRef::JarEntry(icon.trim_start_matches('/').to_string());
                meta.has_icon = true;
            }
            out.push(meta);
        }
    }
    for rel in zips {
        let Ok(path) = crate::utils::safe_join(base, rel) else { continue };
        if let Some((mut meta, thumb)) = read_factorio_zip(&path) {
            meta.key = rel.clone();
            meta.is_file = true;
            if let Some(thumb) = thumb {
                meta.icon = IconRef::JarEntry(thumb);
                meta.has_icon = true;
            }
            out.push(meta);
        }
    }
    use rayon::prelude::*;
    out.par_extend(packages.par_iter().filter_map(|rel| {
        let path = crate::utils::safe_join(base, rel).ok()?;
        Some(sims_meta(rel, read_package_cached(&path)?))
    }));
    out
}

pub(crate) fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else {
        None
    }
}

/// The icon as a `data:` URL, only if it really is a PNG or JPEG.
pub fn icon_data_url(base: &str, key: &str, icon: &IconRef) -> Option<String> {
    use base64::Engine as _;
    let bytes = match icon {
        // Downloaded asynchronously by `get_mod_icon`, never read from disk.
        IconRef::None | IconRef::Remote(_) => return None,
        IconRef::File(rel) => {
            let path = crate::utils::safe_join(base, rel).ok()?;
            if !small_regular_file(&path, MAX_ICON_BYTES) {
                return None;
            }
            std::fs::read(path).ok()?
        }
        IconRef::JarEntry(entry) => {
            let path = crate::utils::safe_join(base, key).ok()?;
            let mut zip = open_bounded_zip(&path, MAX_JAR_BYTES)?;
            zip_entry(&mut zip, entry, MAX_ICON_BYTES)?
        }
        IconRef::Package(res) => {
            let path = crate::utils::safe_join(base, key).ok()?;
            let md = std::fs::symlink_metadata(&path).ok().filter(|m| m.file_type().is_file())?;
            let mut file = std::fs::File::open(&path).ok()?;
            crate::sims_package::read_resource(&mut file, res, md.len(), MAX_ICON_BYTES as u32)?
        }
    };
    let mime = image_mime(&bytes)?;
    Some(format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3];

    #[test]
    fn thunderstore_manifest() {
        let json = r#"{"name":"Valheim_Plus","version_number":"0.9.9","website_url":"https://github.com/valheimPlus","description":"A mod","dependencies":[]}"#;
        let m = parse_manifest_json(json, "valheimPlus-Valheim_Plus").unwrap();
        assert_eq!((m.source.as_str(), m.name.as_str()), ("thunderstore", "Valheim Plus"));
        assert_eq!(m.version.as_deref(), Some("0.9.9"));
        assert_eq!(m.authors, vec!["valheimPlus".to_string()]);
        assert_eq!(m.website.as_deref(), Some("https://github.com/valheimPlus"));
        // A folder name that doesn't match the package gives no guessed author.
        assert!(parse_manifest_json(json, "SomethingElse").unwrap().authors.is_empty());
        assert!(parse_manifest_json(r#"{"name":"x"}"#, "d").is_none(), "not a package without version_number");
    }

    #[test]
    fn smapi_manifest_with_comments_bom_and_trailing_commas() {
        let json = "\u{feff}{\n  // comment\n  \"Name\": \"Lookup Anything\",\n  \"Author\": \"Pathoschild\",\n  \"Version\": \"1.40.0\", /* block */\n  \"Description\": \"See // not a comment\",\n  \"UniqueID\": \"Pathoschild.LookupAnything\",\n  \"UpdateKeys\": [\"Nexus:518\",],\n}";
        let m = parse_manifest_json(json, "LookupAnything").unwrap();
        assert_eq!(m.source, "smapi");
        assert_eq!(m.name, "Lookup Anything");
        assert_eq!(m.id.as_deref(), Some("Pathoschild.LookupAnything"));
        assert_eq!(m.authors, vec!["Pathoschild".to_string()]);
        assert_eq!(m.description.as_deref(), Some("See // not a comment"));
        assert_eq!(m.update_keys, vec!["Nexus:518".to_string()]);
    }

    #[test]
    fn fabric_and_quilt() {
        let fabric = r#"{"schemaVersion":1,"id":"sodium","version":"0.5.8","name":"Sodium","authors":["JellySquid",{"name":"IMS"}],"contact":{"homepage":"https://modrinth.com/mod/sodium"},"icon":{"16":"a.png","128":"assets/sodium/icon.png"}}"#;
        let (m, icon) = parse_fabric(fabric).unwrap();
        assert_eq!(m.name, "Sodium");
        assert_eq!(m.authors, vec!["JellySquid".to_string(), "IMS".to_string()]);
        assert_eq!(icon.as_deref(), Some("assets/sodium/icon.png"));
        let quilt = r#"{"quilt_loader":{"id":"qsl","version":"7.0","metadata":{"name":"QSL","contributors":{"Quilt":"Owner"},"icon":"q.png"}}}"#;
        let (m, icon) = parse_quilt(quilt).unwrap();
        assert_eq!((m.name.as_str(), m.version.as_deref()), ("QSL", Some("7.0")));
        assert_eq!(m.authors, vec!["Quilt".to_string()]);
        assert_eq!(icon.as_deref(), Some("q.png"));
    }

    #[test]
    fn forge_mods_toml_with_placeholder_version_and_multiline_description() {
        let toml = "modLoader=\"javafml\"\nlogoFile=\"jei.png\"\n[[mods]]\nmodId=\"jei\"\nversion=\"${file.jarVersion}\"\ndisplayName=\"Just Enough Items\"\nauthors=\"mezz, others\"\ndescription='''\nShows items\nand recipes\n'''\n[[dependencies.jei]]\nmodId=\"forge\"\n";
        let (m, icon) = parse_mods_toml(toml, Some("15.3.0")).unwrap();
        assert_eq!(m.id.as_deref(), Some("jei"));
        assert_eq!(m.name, "Just Enough Items");
        assert_eq!(m.version.as_deref(), Some("15.3.0"), "placeholder falls back to the jar manifest");
        assert_eq!(m.authors, vec!["mezz".to_string(), "others".to_string()]);
        assert_eq!(m.description.as_deref(), Some("Shows items\nand recipes"));
        assert_eq!(icon.as_deref(), Some("jei.png"));
        let (m, _) = parse_mods_toml(toml, None).unwrap();
        assert_eq!(m.version, None, "an unfilled placeholder is never shown");
    }

    #[test]
    fn mcmod_info_both_shapes() {
        let (m, _) = parse_mcmod_info(r#"[{"modid":"ic2","name":"IndustrialCraft 2","version":"2.2","authorList":["Player"]}]"#).unwrap();
        assert_eq!(m.name, "IndustrialCraft 2");
        let (m, _) = parse_mcmod_info(r#"{"modListVersion":2,"modList":[{"modid":"x"}]}"#).unwrap();
        assert_eq!(m.name, "x");
    }

    #[test]
    fn paradox_descriptor() {
        let text = "version=\"1.2\"\ntags={\n\t\"Gameplay\"\n}\nname=\"Better UI\"\npicture=\"thumb.png\"\nsupported_version=\"1.10.*\"\nremote_file_id=\"123456\"\n";
        let (m, icon) = parse_paradox_descriptor(text).unwrap();
        assert_eq!(m.name, "Better UI");
        assert_eq!(m.version.as_deref(), Some("1.2"));
        assert_eq!(m.website.as_deref(), Some("https://steamcommunity.com/sharedfiles/filedetails/?id=123456"));
        assert_eq!(icon.as_deref(), Some("thumb.png"));
        let (_, icon) = parse_paradox_descriptor("name=\"x\"\npicture=\"../../Windows/win.ini\"").unwrap();
        assert_eq!(icon, None, "a picture path must be a plain image file name");
        let (m, _) = parse_paradox_descriptor("name=\"x\"\nremote_file_id=\"12; rm\"").unwrap();
        assert_eq!(m.website, None);
    }

    #[test]
    fn bannerlord_submodule() {
        let xml = r#"<Module><Name value="Bannerlord &amp; Friends"/><Id value="BF"/><Version value="v1.0.3"/><SubModules><SubModule><Name value="Inner"/></SubModule></SubModules></Module>"#;
        let m = parse_bannerlord(xml).unwrap();
        assert_eq!(m.name, "Bannerlord & Friends");
        assert_eq!(m.id.as_deref(), Some("BF"));
        assert_eq!(m.version.as_deref(), Some("v1.0.3"));
    }

    #[test]
    fn hostile_strings_are_cleaned_and_capped() {
        let json = format!(r#"{{"Name":"{}\u0007\u202e","UniqueID":"a","Version":"1","Author":"{}","Description":"{}"}}"#, "N".repeat(500), "a,".repeat(50), "d".repeat(5000));
        let m = parse_manifest_json(&json, "x").unwrap();
        assert!(m.name.chars().count() <= MAX_NAME && !m.name.contains('\u{7}'));
        assert_eq!(m.authors.len(), MAX_AUTHORS);
        assert_eq!(m.description.unwrap().chars().count(), MAX_DESC);
        let (m, _) = parse_fabric(r#"{"id":"x","contact":{"homepage":"javascript:alert(1)"}}"#).unwrap();
        assert_eq!(m.website, None, "only http(s) links");
        assert!(relaxed_json("{not json").is_none());
    }

    #[test]
    fn rimworld_about_ignores_dependency_names() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<ModMetaData>
  <modDependencies><li><packageId>brrainz.harmony</packageId><displayName>Harmony</displayName><name>Not me</name></li></modDependencies>
  <name>RimHUD &amp; More</name>
  <author>Jaxe</author>
  <packageId>Jaxe.RimHUD</packageId>
  <modVersion>1.16.0</modVersion>
  <url>https://github.com/Jaxe-Dev/RimHUD</url>
  <description><![CDATA[Shows <b>stats</b>]]></description>
</ModMetaData>"#;
        let m = parse_rimworld(xml).unwrap();
        assert_eq!((m.name.as_str(), m.id.as_deref(), m.version.as_deref()), ("RimHUD & More", Some("Jaxe.RimHUD"), Some("1.16.0")));
        assert_eq!(m.authors, vec!["Jaxe".to_string()]);
        assert_eq!(m.description.as_deref(), Some("Shows <b>stats</b>"));
        let m = parse_rimworld("<ModMetaData><name>X</name><authors><li>A</li><li>B</li></authors></ModMetaData>").unwrap();
        assert_eq!(m.authors, vec!["A".to_string(), "B".to_string()]);
        assert!(parse_rimworld("<ModMetaData><nameSpace>x</nameSpace></ModMetaData>").is_none());
    }

    #[test]
    fn zomboid_factorio_darkest_xcom() {
        let (m, poster) = parse_zomboid("name=Better Sorting\nposter=poster.png\nid=BetterSorting\ndescription=Sorts<LINE>things\nauthor=blindcoder").unwrap();
        assert_eq!((m.name.as_str(), m.id.as_deref(), poster.as_deref()), ("Better Sorting", Some("BetterSorting"), Some("poster.png")));
        assert_eq!(m.description.as_deref(), Some("Sorts\nthings"));
        assert_eq!(parse_zomboid("name=x\nposter=../../evil.png").unwrap().1, None);

        let m = parse_factorio(r#"{"name":"Krastorio2","version":"1.3.24","title":"Krastorio 2","author":"raiguard","factorio_version":"1.1"}"#).unwrap();
        assert_eq!((m.name.as_str(), m.website.as_deref()), ("Krastorio 2", Some("https://mods.factorio.com/mod/Krastorio2")));
        assert!(parse_factorio(r#"{"name":"x","version":"1"}"#).is_none(), "not Factorio without factorio_version");

        let (m, icon) = parse_darkest("<project><Title>Marvin Seo</Title><PreviewIconFile>preview_icon.png</PreviewIconFile><PublishedFileId>885957080</PublishedFileId><ItemDescription>A hero</ItemDescription></project>").unwrap();
        assert_eq!((m.name.as_str(), icon.as_deref()), ("Marvin Seo", Some("preview_icon.png")));
        assert_eq!(m.website.as_deref(), Some("https://steamcommunity.com/sharedfiles/filedetails/?id=885957080"));

        let m = parse_xcom2("[mod]\npublishedFileId=0\nTitle=\"Robojumper's Squad Select\"\nDescription=Better squad select\nRequiresXPACK=true").unwrap();
        assert_eq!((m.name.as_str(), m.website.as_deref()), ("Robojumper's Squad Select", None));
    }

    #[test]
    fn wow_toc_titles_lose_colour_codes() {
        let toc = "## Interface: 110200\n## Title: |cff33ff99Deadly|r Boss Mods |TInterface\\Icons\\x:16|t\n## Notes: Raid warnings\n## Author: MysticalOS\n## Version: @project-version@\n## X-Website: https://deadlybossmods.com\nDBM.lua";
        let m = parse_wow_toc(toc).unwrap();
        assert_eq!(m.name, "Deadly Boss Mods");
        assert_eq!(m.version, None, "an unfilled packager placeholder is never shown");
        assert_eq!((m.authors.clone(), m.website.as_deref()), (vec!["MysticalOS".to_string()], Some("https://deadlybossmods.com")));
        assert_eq!(strip_wow_escapes("a||b |Cffffffffc|R"), "a|b c");
    }

    #[test]
    fn extract_finds_the_folder_formats_and_factorio_zips() {
        let base = crate::testutil::temp_dir("mod-meta-more");
        write(&base, "Mods/RimHUD/About/About.xml", b"<ModMetaData><name>RimHUD</name></ModMetaData>");
        write(&base, "Mods/RimHUD/About/Preview.png", PNG);
        write(&base, "Mods/RimHUD/About/PublishedFileId.txt", b"1508850027\r\n");
        write(&base, "Mods/RimHUD/Assemblies/RimHUD.dll", b"MZ");
        write(&base, "AddOns/DBM-Core/DBM-Core_Mainline.toc", b"## Title: DBM Core");
        write(&base, "AddOns/DBM-Core/Other.toc", b"## Title: Wrong");
        write(&base, "AddOns/Stray/NotStray.toc", b"## Title: Not this folder's own toc");
        jar(&base, "mods/Krastorio2_1.3.24.zip", &[("Krastorio2_1.3.24/info.json", br#"{"name":"Krastorio2","title":"Krastorio 2","version":"1.3.24","factorio_version":"1.1"}"#), ("Krastorio2_1.3.24/thumbnail.png", PNG)]);
        jar(&base, "mods/random.zip", &[("readme/info.json", br#"{"name":"x"}"#)]);
        let files: Vec<String> = [
            "Mods/RimHUD/Assemblies/RimHUD.dll",
            "Mods/RimHUD/About/About.xml",
            "AddOns/DBM-Core/DBM-Core_Mainline.toc",
            "AddOns/DBM-Core/Other.toc",
            "AddOns/Stray/NotStray.toc",
            "mods/Krastorio2_1.3.24.zip",
            "mods/random.zip",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let b = base.to_str().unwrap();
        let metas = extract(b, &files);
        assert_eq!(metas.len(), 3, "{metas:?}");
        let rim = metas.iter().find(|m| m.key == "Mods/RimHUD").unwrap();
        assert!(rim.has_icon);
        assert_eq!(rim.website.as_deref(), Some("https://steamcommunity.com/sharedfiles/filedetails/?id=1508850027"));
        assert!(icon_data_url(b, &rim.key, &rim.icon).unwrap().starts_with("data:image/png"));
        assert_eq!(metas.iter().find(|m| m.key == "AddOns/DBM-Core").unwrap().name, "DBM Core");
        let k2 = metas.iter().find(|m| m.key == "mods/Krastorio2_1.3.24.zip").unwrap();
        assert!(k2.is_file && k2.has_icon);
        assert!(icon_data_url(b, &k2.key, &k2.icon).unwrap().starts_with("data:image/png"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn sims_names_from_files() {
        let n = |f: &str| sims_name_from_file(f);
        assert_eq!(n("[SEOULSOUL] 2026_#148_No Jacket Ver.package"), ("2026 #148 No Jacket Ver".into(), Some("SEOULSOUL".into())));
        assert_eq!(n("(Bluepill) Keonho Hair.package.disabled"), ("Keonho Hair".into(), Some("Bluepill".into())));
        assert_eq!(n("serenity_SookieShorts.package"), ("serenity SookieShorts".into(), None));
        assert_eq!(n("[KAT].package"), ("[KAT]".into(), Some("KAT".into())), "a tag alone stays the name");
        assert_eq!(n("[unclosed name.package"), ("[unclosed name".into(), None));
    }

    #[test]
    fn sims_meta_prefers_the_catalog_name_and_reads_by_lines_as_authors() {
        use crate::sims_package::PackageInfo;
        let info = PackageInfo { object_name: Some("Cinnamon Roll".into()), object_desc: Some("by icemunmun".into()), items: 3, thumbnail: None, sims3: false, cc_ids: Default::default() };
        let m = sims_meta("Mods/food/icemunmun_CinnamonRolls.package", info);
        assert_eq!((m.name.as_str(), m.derived_name, m.is_file), ("Cinnamon Roll", false, true));
        assert_eq!((m.authors.clone(), m.description.clone(), m.items), (vec!["icemunmun".to_string()], None, Some(3)));
        assert!(!m.has_icon);

        let info = PackageInfo {
            object_name: Some("SYB Spiral staircase".into()),
            object_desc: Some("<font color='#ae0000'>Needs the portal CC</font>\r\nMore at s4cc.syboulette.fr".into()),
            ..Default::default()
        };
        let m = sims_meta("[SYB] stairs.package", info);
        assert_eq!(m.description.as_deref(), Some("Needs the portal CC\nMore at s4cc.syboulette.fr"));
        assert_eq!(m.authors, vec!["SYB".to_string()]);

        let m = sims_meta("Mods/[KAT]AbsShadow01.package", PackageInfo { items: 440, ..Default::default() });
        assert_eq!((m.name.as_str(), m.derived_name), ("AbsShadow01", true));
    }

    #[test]
    fn extract_reads_sims_packages_and_their_thumbnails() {
        use crate::sims_package::{tests as pkg, THUMB_TYPES, T_COBJ, T_STBL};
        let base = crate::testutil::temp_dir("mod-meta-sims");
        let bytes = pkg::package(&[
            (T_COBJ, 1, pkg::cobj(1, 2), true),
            (T_STBL, 1, pkg::stbl(&[(1, "Goose Wallpaper"), (2, "by BML")]), true),
            (THUMB_TYPES[1], 1, pkg::JPEG.to_vec(), true),
        ]);
        write(&base, "Mods/BML_Goose.package", &bytes);
        write(&base, "Mods/old.package.disabled", &bytes);
        write(&base, "Mods/broken.package", b"DBPF garbage");
        let files = vec!["Mods/BML_Goose.package".to_string(), "Mods/old.package.disabled".to_string(), "Mods/broken.package".to_string()];
        let b = base.to_str().unwrap();
        let metas = extract(b, &files);
        assert_eq!(metas.len(), 2, "{metas:?}");
        let goose = metas.iter().find(|m| m.key == "Mods/BML_Goose.package").unwrap();
        assert_eq!((goose.name.as_str(), goose.source.as_str()), ("Goose Wallpaper", "sims4"));
        assert_eq!(goose.authors, vec!["BML".to_string()]);
        assert!(icon_data_url(b, &goose.key, &goose.icon).unwrap().starts_with("data:image/jpeg;base64,"));

        // A rewritten file (new size) is read again, not served from the cache.
        let plain = pkg::package(&[(THUMB_TYPES[0], 1, b"not an image".to_vec(), false)]);
        write(&base, "Mods/BML_Goose.package", &plain);
        let metas = extract(b, &files[..1]);
        assert!(metas[0].derived_name && metas[0].has_icon);
        assert!(icon_data_url(b, &metas[0].key, &metas[0].icon).is_none(), "not a JPEG/PNG: no data URL");
        let _ = std::fs::remove_dir_all(&base);
    }

    fn write(base: &Path, rel: &str, bytes: &[u8]) {
        let p = base.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
    }

    fn jar(base: &Path, rel: &str, entries: &[(&str, &[u8])]) {
        use std::io::Write;
        let p = base.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let mut z = zip::ZipWriter::new(std::fs::File::create(p).unwrap());
        for (name, data) in entries {
            z.start_file(*name, zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated)).unwrap();
            z.write_all(data).unwrap();
        }
        z.finish().unwrap();
    }

    #[test]
    fn zip_entry_count_reads_the_directory_size_without_parsing_it() {
        let base = crate::testutil::temp_dir("zip-count");
        jar(&base, "a.jar", &[("x.txt", b"1"), ("y.txt", b"2"), ("fabric.mod.json", b"{}")]);
        let mut f = std::fs::File::open(base.join("a.jar")).unwrap();
        assert_eq!(zip_entry_count(&mut f), Some(3));
        assert!(open_bounded_zip(&base.join("a.jar"), MAX_JAR_BYTES).is_some());

        // A forged directory size (as a zip bomb would claim) is refused before opening.
        let mut bytes = std::fs::read(base.join("a.jar")).unwrap();
        let eocd = bytes.windows(4).rposition(|w| w == [0x50, 0x4b, 0x05, 0x06]).unwrap();
        bytes[eocd + 10..eocd + 12].copy_from_slice(&0xFFFEu16.to_le_bytes());
        bytes[eocd + 8..eocd + 10].copy_from_slice(&0xFFFEu16.to_le_bytes());
        std::fs::write(base.join("b.jar"), &bytes).unwrap();
        let mut f = std::fs::File::open(base.join("b.jar")).unwrap();
        assert_eq!(zip_entry_count(&mut f), Some(0xFFFE));

        std::fs::write(base.join("c.jar"), b"not a zip at all").unwrap();
        assert!(open_bounded_zip(&base.join("c.jar"), MAX_JAR_BYTES).is_none());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn extract_finds_folder_and_jar_mods_from_manifest_paths_only() {
        let base = crate::testutil::temp_dir("mod-meta");
        write(&base, "BepInEx/plugins/Auth-Cool_Mod/manifest.json", br#"{"name":"Cool_Mod","version_number":"1.0.0"}"#);
        write(&base, "BepInEx/plugins/Auth-Cool_Mod/icon.png", PNG);
        write(&base, "BepInEx/plugins/Auth-Cool_Mod/sub/CoolMod.dll", b"MZ");
        // A mod folder no scanned file lives in is never looked at.
        write(&base, "BepInEx/plugins/Unscanned/manifest.json", br#"{"name":"Hidden","version_number":"1"}"#);
        jar(&base, "mods/sodium.jar", &[("fabric.mod.json", br#"{"id":"sodium","name":"Sodium","icon":"icon.png"}"#), ("icon.png", PNG)]);
        jar(&base, "mods/broken.jar", &[("readme.txt", b"hi")]);
        write(&base, "mods/notajar.jar", b"garbage");

        let files = vec![
            "BepInEx/plugins/Auth-Cool_Mod/sub/CoolMod.dll".to_string(),
            "mods/sodium.jar".to_string(),
            "mods/broken.jar".to_string(),
            "mods/notajar.jar".to_string(),
        ];
        let b = base.to_str().unwrap();
        let metas = extract(b, &files);
        assert_eq!(metas.len(), 2, "{metas:?}");
        let cool = metas.iter().find(|m| m.key == "BepInEx/plugins/Auth-Cool_Mod").unwrap();
        assert_eq!(cool.name, "Cool Mod");
        assert!(cool.has_icon && !cool.is_file);
        let sodium = metas.iter().find(|m| m.key == "mods/sodium.jar").unwrap();
        assert!(sodium.is_file && sodium.has_icon);

        let url = icon_data_url(b, &cool.key, &cool.icon).unwrap();
        assert!(url.starts_with("data:image/png;base64,"));
        assert!(icon_data_url(b, &sodium.key, &sodium.icon).unwrap().starts_with("data:image/png"));
        // Not an image: no data URL, even with a .png name.
        write(&base, "BepInEx/plugins/Auth-Cool_Mod/icon.png", b"<script>");
        assert!(icon_data_url(b, &cool.key, &cool.icon).is_none());
        // Traversal in an icon reference is refused by safe_join.
        assert!(icon_data_url(b, "x", &IconRef::File("../../etc/passwd".into())).is_none());
        let _ = std::fs::remove_dir_all(&base);
    }
}
