//! Sims 4 Tray (saved households, lots and rooms): names, thumbnails and the
//! CC an item uses.
//!
//! Every file of one item shares an instance id in its name,
//! `0x<type>!0x<instance>.<ext>`: a `.trayitem` (protobuf metadata: kind,
//! name, description), the data (`.householdbinary`, `.blueprint`, `.room`)
//! and thumbnails (`.hhi`, `.bpi`, `.rmi`). Sim portraits (`.sgi`) are keyed
//! by Sim, not by item, so they stay out of the groups.
//!
//! Checked against a real Tray folder (2026-10, 23 households, 13 lots,
//! 3 rooms, about 2,800 CC packages):
//! - Thumbnails are a 24-byte header (data length first) and a JFIF XORed
//!   with a fixed 8-byte key. 139 of 165 decoded completely; in the rest the
//!   last part of the image isn't XORed and we never found the boundary, so
//!   those fall back to the item's other thumbnails or none.
//! - Items name the CC they use by resource instance (CAS parts, catalog
//!   objects), the same 64-bit ids the packages carry. Households keep them
//!   in protobuf fields; lots and rooms also pack them as raw little-endian
//!   u64s in non-protobuf sections, which a strict protobuf walk misses
//!   (21 of 247 ids found). So every byte offset is tried as both a varint
//!   and a u64 and checked against the known CC ids. With ~130k 64-bit ids
//!   a random hit is ~1e-9 per offset; 32-bit ids (EA's own objects and a
//!   few creators) matched noise all over, so they are skipped.
//!
//! Tray files come from friends via sync, i.e. untrusted: sizes are capped
//! and nothing is trusted beyond the bytes read.
use std::collections::{BTreeMap, BTreeSet};

/// Big households run to ~1 MB; anything past this isn't a Tray file.
pub const MAX_TRAY_FILE_BYTES: u64 = 32 * 1024 * 1024;
pub const MAX_THUMBNAIL_BYTES: u64 = 4 * 1024 * 1024;
/// Below this an id is EA's (or noise); see the module docs.
pub const MIN_CC_ID: u64 = 1 << 32;

const THUMB_KEY: [u8; 8] = [0x41, 0x25, 0xE6, 0xCD, 0x47, 0xBA, 0xB2, 0x1A];
const THUMB_HEADER: usize = 24;
const DATA_EXTENSIONS: &[&str] = &["householdbinary", "blueprint", "room"];
const THUMB_EXTENSIONS: &[&str] = &["hhi", "bpi", "rmi"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TrayKind {
    Household,
    Lot,
    Room,
}

impl TrayKind {
    /// The `.trayitem` type (in its file name and its metadata).
    pub(crate) fn from_type(t: u64) -> Option<Self> {
        match t {
            1 => Some(Self::Household),
            2 => Some(Self::Lot),
            3 => Some(Self::Room),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TrayFileName {
    pub rtype: u32,
    pub instance: u64,
    /// Lowercase.
    pub ext: String,
}

/// `0x00000002!0x01f11732daef11c4.bpi` → (2, 0x01f11732daef11c4, "bpi").
pub fn parse_file_name(name: &str) -> Option<TrayFileName> {
    let (stem, ext) = name.rsplit_once('.')?;
    let (t, i) = stem.split_once('!')?;
    let hex = |s: &str, max: usize| {
        let s = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))?;
        (!s.is_empty() && s.len() <= max).then_some(())?;
        u64::from_str_radix(s, 16).ok()
    };
    Some(TrayFileName { rtype: hex(t, 8)? as u32, instance: hex(i, 16)?, ext: ext.to_ascii_lowercase() })
}

/// One saved item's files (relative paths as given).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TrayGroup {
    pub instance: u64,
    pub item: Option<String>,
    /// The type from the `.trayitem` file name; the metadata has it too.
    pub item_type: u32,
    pub data: Vec<String>,
    /// Thumbnails, lowest type first (`…02` is the main picture).
    pub thumbs: Vec<String>,
}

/// Group Tray paths by item. Only groups with a `.trayitem` are items: the
/// gallery shows what the game shows.
pub fn group(paths: &[String]) -> Vec<TrayGroup> {
    let mut groups: BTreeMap<u64, (TrayGroup, Vec<(u32, String)>)> = BTreeMap::new();
    for p in paths {
        let name = p.rsplit(['/', '\\']).next().unwrap_or(p);
        let Some(f) = parse_file_name(name) else { continue };
        let (g, thumbs) = groups.entry(f.instance).or_insert_with(|| (TrayGroup { instance: f.instance, ..Default::default() }, Vec::new()));
        match f.ext.as_str() {
            "trayitem" => {
                g.item = Some(p.clone());
                g.item_type = f.rtype;
            }
            e if DATA_EXTENSIONS.contains(&e) => g.data.push(p.clone()),
            e if THUMB_EXTENSIONS.contains(&e) => thumbs.push((f.rtype, p.clone())),
            _ => {}
        }
    }
    groups
        .into_values()
        .filter(|(g, _)| g.item.is_some())
        .map(|(mut g, mut thumbs)| {
            thumbs.sort();
            g.thumbs = thumbs.into_iter().map(|(_, p)| p).collect();
            g.data.sort();
            g
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct ItemMeta {
    pub kind: Option<TrayKind>,
    pub name: String,
    pub description: String,
}

fn varint(b: &[u8], mut p: usize) -> Option<(u64, usize)> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let x = *b.get(p)?;
        p += 1;
        v |= u64::from(x & 0x7F) << shift;
        if x & 0x80 == 0 {
            return Some((v, p));
        }
    }
    None
}

/// A `.trayitem`: 8-byte header (zero, length), then a protobuf whose
/// field 2 is the kind, 4 the name and 5 the description. Protobuf leaves
/// empty strings out, so an unnamed item has no field 4 at all: any message
/// that parses counts.
pub fn read_item_meta(b: &[u8]) -> Option<ItemMeta> {
    let len = u32::from_le_bytes(b.get(4..8)?.try_into().ok()?) as usize;
    let end = 8usize.checked_add(len)?.min(b.len());
    let mut p = 8;
    let mut meta = ItemMeta { kind: None, name: String::new(), description: String::new() };
    while p < end {
        let (key, q) = varint(b, p)?;
        p = q;
        match key & 7 {
            0 => {
                let (v, q) = varint(b, p)?;
                p = q;
                if key >> 3 == 2 {
                    meta.kind = TrayKind::from_type(v);
                }
            }
            1 => p = p.checked_add(8)?,
            5 => p = p.checked_add(4)?,
            2 => {
                let (n, q) = varint(b, p)?;
                let n = usize::try_from(n).ok()?;
                let stop = q.checked_add(n).filter(|&s| s <= end)?;
                let bytes = &b[q..stop];
                // Shown in the UI; the game caps these far lower.
                let text = || String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]).trim().to_string();
                match key >> 3 {
                    4 => meta.name = text(),
                    5 => meta.description = text(),
                    _ => {}
                }
                p = stop;
            }
            _ => return None,
        }
    }
    Some(meta)
}

/// The JPEG inside a Tray thumbnail, or None if it doesn't decode to one
/// (see the module docs for the files that don't).
pub fn decode_thumbnail(b: &[u8]) -> Option<Vec<u8>> {
    let len = u32::from_le_bytes(b.get(..4)?.try_into().ok()?) as usize;
    let data = b.get(THUMB_HEADER..)?;
    if len != data.len() {
        return None;
    }
    let out: Vec<u8> = data.iter().enumerate().map(|(i, x)| x ^ THUMB_KEY[i % 8]).collect();
    // The image ends before the file does (a few padding bytes follow); no
    // end marker means the partly-XORed kind, which decodes to garbage.
    let has_end = out.windows(2).rev().take(64).any(|w| w == [0xFF, 0xD9]);
    (out.starts_with(&[0xFF, 0xD8, 0xFF]) && has_end).then_some(out)
}

/// The CC ids an item's data file uses, out of the ids `known` accepts.
pub fn referenced_ids(b: &[u8], known: impl Fn(u64) -> bool) -> BTreeSet<u64> {
    let mut out = BTreeSet::new();
    for i in 0..b.len() {
        if let Some(w) = b.get(i..i + 8) {
            let v = u64::from_le_bytes(w.try_into().unwrap_or_default());
            if v >= MIN_CC_ID && known(v) {
                out.insert(v);
            }
        }
        if let Some((v, _)) = varint(b, i) {
            if v >= MIN_CC_ID && known(v) {
                out.insert(v);
            }
        }
    }
    out
}

/// Protocol feature: the host answers `CcIndexRequest`.
pub const FEATURE: &str = "tray_cc";
/// A host's whole Mods folder, so friends can match Tray items against it.
const MAX_INDEX_IDS: usize = 4_000_000;

/// One package in a `CcIndexResponse`: its ids as little-endian u64s, in
/// base64 (a JSON number array was ~3x the size for ~130k ids).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CcIndexFile {
    pub path: String,
    pub ids: String,
}

/// Which packages hold which CC ids: (id, file) pairs sorted by id, 12 bytes
/// each. A map with a list per id cost ~5x that, which mattered for a reply
/// a hostile host can fill to the message limit.
#[derive(Debug, Clone, Default)]
pub struct CcIndex {
    pub files: Vec<String>,
    entries: Vec<(u64, u32)>,
    /// One bit per id hash: `referenced_ids` asks about every byte offset of
    /// every Tray file, and a binary search for each made a real Tray folder
    /// (37 MB, 86 items, 4k CC packages) take 14 s to match.
    filter: Vec<u64>,
}

const FILTER_BITS: u32 = 24;

fn filter_bit(id: u64) -> usize {
    (id.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - FILTER_BITS)) as usize
}

impl CcIndex {
    /// Stops taking files once `MAX_INDEX_IDS` is reached; with a lazy
    /// iterator (`decode`) the rest is never even decoded.
    pub fn from_files(files: impl IntoIterator<Item = (String, Vec<u64>)>) -> Self {
        Self::from_files_capped(files, MAX_INDEX_IDS)
    }

    fn from_files_capped(files: impl IntoIterator<Item = (String, Vec<u64>)>, cap: usize) -> Self {
        let mut index = Self::default();
        for (path, ids) in files {
            let mut ids: Vec<u64> = ids.into_iter().filter(|&id| id >= MIN_CC_ID).collect();
            ids.sort_unstable();
            ids.dedup();
            if index.entries.len() + ids.len() > cap {
                break;
            }
            if ids.is_empty() {
                continue;
            }
            let n = index.files.len() as u32;
            index.files.push(path);
            index.entries.extend(ids.into_iter().map(|id| (id, n)));
        }
        index.entries.sort_unstable();
        if !index.entries.is_empty() {
            index.filter = vec![0u64; (1usize << FILTER_BITS) / 64];
            for &(id, _) in &index.entries {
                let b = filter_bit(id);
                index.filter[b / 64] |= 1 << (b % 64);
            }
        }
        index
    }

    fn range(&self, id: u64) -> &[(u64, u32)] {
        let start = self.entries.partition_point(|e| e.0 < id);
        let end = start + self.entries[start..].partition_point(|e| e.0 == id);
        &self.entries[start..end]
    }

    pub fn contains(&self, id: u64) -> bool {
        if self.filter.is_empty() {
            return false;
        }
        let b = filter_bit(id);
        if self.filter[b / 64] & (1 << (b % 64)) == 0 {
            return false;
        }
        !self.range(id).is_empty()
    }

    /// The packages holding `id`.
    pub fn files_with(&self, id: u64) -> impl Iterator<Item = &str> {
        self.range(id).iter().filter_map(|&(_, i)| self.files.get(i as usize).map(String::as_str))
    }

    pub fn encode(&self) -> Vec<CcIndexFile> {
        use base64::Engine as _;
        let mut ids: Vec<Vec<u8>> = vec![Vec::new(); self.files.len()];
        for &(id, i) in &self.entries {
            ids[i as usize].extend(id.to_le_bytes());
        }
        self.files
            .iter()
            .zip(ids)
            .map(|(path, b)| CcIndexFile { path: path.clone(), ids: base64::engine::general_purpose::STANDARD.encode(b) })
            .collect()
    }

    /// From a host's reply. Entries that don't decode are dropped; paths are
    /// only ever compared with the host's manifest, never joined to a folder.
    pub fn decode(files: Vec<CcIndexFile>) -> Self {
        use base64::Engine as _;
        Self::from_files(files.into_iter().filter(|f| f.path.len() <= 1024).filter_map(|f| {
            let b = base64::engine::general_purpose::STANDARD.decode(f.ids.as_bytes()).ok()?;
            (b.len() % 8 == 0).then(|| (f.path, b.chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().unwrap_or_default())).collect()))
        }))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
        loop {
            let b = (v & 0x7F) as u8;
            v >>= 7;
            if v == 0 {
                out.push(b);
                return;
            }
            out.push(b | 0x80);
        }
    }

    /// A `.trayitem` like the game writes (fields 1–5).
    pub(crate) fn trayitem(kind: u64, name: &str, desc: &str) -> Vec<u8> {
        let mut msg = vec![0x08];
        encode_varint(0x0005_1726_df2f_021c, &mut msg);
        msg.push(0x10);
        encode_varint(kind, &mut msg);
        msg.extend([0x1A, 16]);
        msg.extend([0u8; 16]);
        for (field, s) in [(4u8, name), (5, desc)] {
            msg.push(field << 3 | 2);
            encode_varint(s.len() as u64, &mut msg);
            msg.extend(s.as_bytes());
        }
        let mut b = vec![0u8; 4];
        b.extend((msg.len() as u32).to_le_bytes());
        b.extend(msg);
        b
    }

    /// A thumbnail file holding `jpeg`, as the game obfuscates it.
    pub(crate) fn thumbnail(jpeg: &[u8]) -> Vec<u8> {
        let mut b = (jpeg.len() as u32).to_le_bytes().to_vec();
        b.extend([0u8; 4]);
        b.extend([0x8E, 0xFC, 0x24, 0x48, 0x9B, 0x78, 0x0E, 0x3C, 2, 0, 0, 0, 0, 0, 0, 0]);
        b.extend(jpeg.iter().enumerate().map(|(i, x)| x ^ THUMB_KEY[i % 8]));
        b
    }

    #[test]
    fn file_names_parse() {
        let f = parse_file_name("0x00000002!0x01f11732daef11c4.BPI").unwrap();
        assert_eq!((f.rtype, f.instance, f.ext.as_str()), (2, 0x01f1_1732_daef_11c4, "bpi"));
        for bad in ["readme.txt", "0x2!.bpi", "0x00000002!0x1f11732daef11c4ff.bpi", "02!0x1.bpi", "0xzz!0x1.bpi"] {
            assert_eq!(parse_file_name(bad), None, "{bad}");
        }
    }

    #[test]
    fn groups_need_a_trayitem_and_skip_sim_portraits() {
        let paths: Vec<String> = [
            "Tray/0x00000000!0x00051726df2f021c.householdbinary",
            "Tray/0x00000001!0x00051726df2f021c.trayitem",
            "Tray/0x6a1b9103!0x00051726df2f021c.hhi",
            "Tray/0x6a1b9102!0x00051726df2f021c.hhi",
            "Tray/0x00000013!0x00c817475aaaaaaa.sgi",
            "Tray/0x00000000!0x0000000000000abc.blueprint", // no trayitem: not an item
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let g = group(&paths);
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].item_type, 1);
        assert_eq!(g[0].data, vec![paths[0].clone()]);
        assert_eq!(g[0].thumbs, vec![paths[3].clone(), paths[2].clone()], "lowest type first");
    }

    #[test]
    fn item_meta_reads_kind_name_and_description() {
        let m = read_item_meta(&trayitem(2, "Willow Creek Café", "Cozy <3")).unwrap();
        assert_eq!(m, ItemMeta { kind: Some(TrayKind::Lot), name: "Willow Creek Café".into(), description: "Cozy <3".into() });
        assert_eq!(read_item_meta(&trayitem(9, "X", "")).unwrap().kind, None);
        assert_eq!(read_item_meta(b"\0\0\0\0\xff\xff\xff\xff\x22\x40"), None, "length past the end");
        assert_eq!(read_item_meta(&[]), None);
        // An unnamed item: the game leaves the empty name out entirely.
        let unnamed = [0, 0, 0, 0, 2, 0, 0, 0, 0x10, 3];
        assert_eq!(read_item_meta(&unnamed), Some(ItemMeta { kind: Some(TrayKind::Room), name: String::new(), description: String::new() }));
    }

    #[test]
    fn thumbnails_decode_and_bad_ones_are_refused() {
        let jpeg = [&[0xFF, 0xD8, 0xFF, 0xE0][..], b"0123456789abcdef", &[0xFF, 0xD9], &[0; 8]].concat();
        assert_eq!(decode_thumbnail(&thumbnail(&jpeg)).unwrap(), jpeg);
        let mut wrong_len = thumbnail(&jpeg);
        wrong_len[0] ^= 1;
        assert_eq!(decode_thumbnail(&wrong_len), None);
        let no_end = [&[0xFF, 0xD8, 0xFF, 0xE0][..], b"0123456789abcdef"].concat();
        assert_eq!(decode_thumbnail(&thumbnail(&no_end)), None);
        assert_eq!(decode_thumbnail(&[1, 2, 3]), None);
    }

    #[test]
    fn ids_are_found_as_varints_and_raw_u64s() {
        let (a, b, ea, unknown) = (0x8A12_3456_789A_BCDEu64, 0x0852_54E6_CDD8_C3DAu64, 0x0000_0000_2F67_7A40u64, 0x9999_0000_1111_2222u64);
        let known = [a, b, ea];
        let mut data = vec![0x0A, 0x03, 1, 2, 3, 0x20];
        encode_varint(a, &mut data);
        data.extend([7, 7, 7]);
        data.extend(b.to_le_bytes());
        encode_varint(ea, &mut data);
        data.extend(unknown.to_le_bytes());
        let found = referenced_ids(&data, |v| known.contains(&v));
        assert_eq!(found, BTreeSet::from([a, b]), "32-bit ids are skipped");
        assert!(referenced_ids(&[0xFF; 3], |_| true).is_empty());
    }

    #[test]
    fn cc_index_round_trips_and_drops_junk() {
        let (a, b) = (0x8A12_3456_789A_BCDEu64, 0x0852_54E6_CDD8_C3DAu64);
        let index = CcIndex::from_files([
            ("Mods/a.package".to_string(), vec![a, b]),
            ("Mods/empty.package".to_string(), vec![]),
            ("Mods/b.package".to_string(), vec![b, 7, b]),
            ("Mods/only_short_ids.package".to_string(), vec![7]),
        ]);
        assert_eq!(index.files, ["Mods/a.package", "Mods/b.package"]);
        let mut wire = index.encode();
        wire.push(CcIndexFile { path: "Mods/bad.package".into(), ids: "not base64!".into() });
        wire.push(CcIndexFile { path: "Mods/odd.package".into(), ids: "AAAA".into() }); // 3 bytes
        let back = CcIndex::decode(wire);
        assert!(back.contains(a) && back.contains(b) && !back.contains(7));
        assert_eq!(back.files_with(b).collect::<Vec<_>>(), ["Mods/a.package", "Mods/b.package"]);
        assert_eq!(back.files_with(a).collect::<Vec<_>>(), ["Mods/a.package"]);
        assert_eq!(back.files.len(), 2);

        let mut decoded = 0;
        let capped = CcIndex::from_files_capped(
            (0..10u64).map(|i| {
                decoded += 1;
                (format!("Mods/{i}.package"), vec![a + i, b + i])
            }),
            5,
        );
        assert_eq!((capped.files.len(), decoded), (2, 3), "stops at the cap without reading the rest");
    }
}
