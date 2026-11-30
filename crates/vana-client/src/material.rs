//! Material maps (ours, not retail): a normal map and a roughness / metal map per texture, from a material pack in
//! `<data>/materials` (made by `mat-pack`, texpack.rs). The pack indexes textures by Texture::content_key, so one map
//! serves the stock image and every pack copy it was indexed for. A copy it was not indexed for (another build of the
//! HD pack, or another pack) takes its stock image's maps: dat/overlay.rs hands over each copy's stock key.
//!
//! `index.bin`: "VMIX", u32 count, then count x (u64 content key, u64 map key), sorted by content key.
//! `maps/<first two hex digits>/<map key>.vmat`: "VMAT", u32 version (1), u32 width, u32 height, u32 levels, then the
//! normal map's BC5 levels (x, y; DirectX: y down the image), then the roughness / metal map's BC5 levels.

use crate::lock::Locked;
use crate::lock::RwLocked;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock, Weak};

pub const INDEX_MAGIC: &[u8; 4] = b"VMIX";
pub const MAP_MAGIC: &[u8; 4] = b"VMAT";

/// One texture's maps, both BC5 with `levels` mips from `width` x `height` (each a multiple of 4).
pub struct Material {
    pub width: u32,
    pub height: u32,
    pub levels: u32,
    pub normal: Vec<u8>,
    pub rough_metal: Vec<u8>,
    /// The two maps on the GPU (normal, roughness / metal), uploaded once for every texture that shares them.
    pub gpu: std::sync::OnceLock<(wgpu::TextureView, wgpu::TextureView)>,
    /// Parallax (ours): the heights worked out from the normal map, the first time a load wants them (`attach`
    /// while Parallax is on); None where the map is too small.
    pub heights: std::sync::OnceLock<Option<Height>>,
    /// The heights on the GPU (render material_bind_group).
    pub heights_gpu: std::sync::OnceLock<wgpu::TextureView>,
}

/// A height map (R8, 255 the surface's top) with its mips down to 1 texel.
pub struct Height {
    pub width: u32,
    pub height: u32,
    pub levels: u32,
    pub data: Vec<u8>,
}

/// The largest side of a height map: parallax needs the relief's shape, not the normal map's fine grain.
const HEIGHT_SIDE: u32 = 256;

/// The depth a height map spans, in its texels (zone.wgsl parallax): deeper relief is squeezed into it.
pub const HEIGHT_TEXELS: f32 = 12.0;

/// The heights whose slopes the normal map holds: the slopes from the level nearest HEIGHT_SIDE, and Poisson's
/// equation solved over them with the texture wrapping (FFXI's ground and walls tile).
pub fn heights(m: &Material) -> Option<Height> {
    let l = (0..m.levels).find(|&l| (m.width >> l).max(m.height >> l) <= HEIGHT_SIDE)?;
    let (w, h) = ((m.width >> l) as usize, (m.height >> l) as usize);
    let start: usize = (0..l).map(|k| level_size(m.width >> k, m.height >> k)).sum();
    let mut rgba = vec![0u8; w * h * 4];
    texpresso::Format::Bc5.decompress(m.normal.get(start..start + level_size(w as u32, h as u32))?, w, h, &mut rgba);
    // The slope along +u and +v (DirectX: y down the image, along +v); a normal over 80° from flat is held there.
    let slope: Vec<[f32; 2]> = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| {
            let (x, y) = (p[0] as f32 / 127.5 - 1.0, p[1] as f32 / 127.5 - 1.0);
            let z = (1.0 - x * x - y * y).max(0.03).sqrt();
            [-x / z, -y / z]
        })
        .collect();
    let at = |x: usize, y: usize| slope[(y % h) * w + x % w];
    // The Laplacian of the heights: the change of the slope between texel centres (each the mean of two texels').
    let f: Vec<f32> = (0..w * h)
        .map(|i| {
            let (x, y) = (i % w, i / w);
            let (l, r, u, d) = (at(x + w - 1, y), at(x + 1, y), at(x, y + h - 1), at(x, y + 1));
            0.5 * (r[0] - l[0] + d[1] - u[1])
        })
        .collect();
    let z = poisson(&f, w, h);
    let (lo, hi) = z.iter().fold((f32::MAX, f32::MIN), |(a, b), &v| (a.min(v), b.max(v)));
    let span = (hi - lo).max(HEIGHT_TEXELS);
    let mut level: Vec<f32> = z.iter().map(|v| 1.0 - (hi - v) / span).collect();
    let (mut lw, mut lh) = (w, h);
    let mut data = Vec::with_capacity(w * h * 4 / 3 + 4);
    let mut levels = 1;
    loop {
        data.extend(level.iter().map(|v| (v * 255.0 + 0.5).clamp(0.0, 255.0) as u8));
        if lw == 1 && lh == 1 {
            break;
        }
        let (nw, nh) = ((lw / 2).max(1), (lh / 2).max(1));
        level = (0..nw * nh)
            .map(|i| {
                let (x, y) = (i % nw * lw / nw, i / nw * lh / nh);
                let (x1, y1) = ((x + 1).min(lw - 1), (y + 1).min(lh - 1));
                0.25 * (level[y * lw + x] + level[y * lw + x1] + level[y1 * lw + x] + level[y1 * lw + x1])
            })
            .collect();
        (lw, lh, levels) = (nw, nh, levels + 1);
    }
    Some(Height { width: w as u32, height: h as u32, levels, data })
}

/// Solves the wrapping Poisson equation (laplacian z = f, texel spacing 1) by nested grids: the half-size problem
/// first, its answer spread back as the start, then Gauss-Seidel sweeps for what the coarse grid could not hold.
fn poisson(f: &[f32], w: usize, h: usize) -> Vec<f32> {
    let mut z = if w >= 8 && h >= 8 && w % 2 == 0 && h % 2 == 0 {
        let (cw, ch) = (w / 2, h / 2);
        // Twice the spacing: four times the Laplacian, so the block's sum.
        let fc: Vec<f32> = (0..cw * ch)
            .map(|i| {
                let (x, y) = (2 * (i % cw), 2 * (i / cw));
                f[y * w + x] + f[y * w + x + 1] + f[(y + 1) * w + x] + f[(y + 1) * w + x + 1]
            })
            .collect();
        let zc = poisson(&fc, cw, ch);
        (0..w * h).map(|i| zc[(i / w / 2) * cw + i % w / 2]).collect()
    } else {
        vec![0.0; w * h]
    };
    let sweeps = if w >= 8 && h >= 8 { 12 } else { 64 };
    for _ in 0..sweeps {
        for y in 0..h {
            let (u, d) = ((y + h - 1) % h * w, (y + 1) % h * w);
            for x in 0..w {
                let (l, r) = ((x + w - 1) % w, (x + 1) % w);
                z[y * w + x] = 0.25 * (z[y * w + l] + z[y * w + r] + z[u + x] + z[d + x] - f[y * w + x]);
            }
        }
    }
    z
}

impl Material {
    /// No maps yet (the fields filled in by the caller).
    pub fn empty() -> Material {
        Material {
            width: 0,
            height: 0,
            levels: 0,
            normal: Vec::new(),
            rough_metal: Vec::new(),
            gpu: Default::default(),
            heights: Default::default(),
            heights_gpu: Default::default(),
        }
    }

    /// The byte size of a BC5 chain.
    pub fn chain_size(w: u32, h: u32, levels: u32) -> usize {
        (0..levels).map(|l| level_size(w >> l, h >> l)).sum()
    }

    pub fn parse(b: &[u8]) -> Option<Material> {
        let u = |at: usize| Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?));
        if b.get(..4)? != MAP_MAGIC || u(4)? != 1 {
            return None;
        }
        let (width, height, levels) = (u(8)?, u(12)?, u(16)?);
        let ok = levels >= 1
            && width % 4 == 0
            && height % 4 == 0
            && (width >> (levels - 1)) >= 4
            && (height >> (levels - 1)) >= 4;
        if !ok {
            return None;
        }
        let n = Self::chain_size(width, height, levels);
        let normal = b.get(20..20 + n)?.to_vec();
        let rough_metal = b.get(20 + n..20 + 2 * n)?.to_vec();
        Some(Material { width, height, levels, normal, rough_metal, ..Material::empty() })
    }

    pub fn write(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(20 + self.normal.len() + self.rough_metal.len());
        b.extend_from_slice(MAP_MAGIC);
        for v in [1, self.width, self.height, self.levels] {
            b.extend_from_slice(&u32::to_le_bytes(v));
        }
        b.extend_from_slice(&self.normal);
        b.extend_from_slice(&self.rough_metal);
        b
    }
}

/// A BC5 level: 16 bytes a 4 x 4 block.
pub fn level_size(w: u32, h: u32) -> usize {
    (w.div_ceil(4) * h.div_ceil(4) * 16) as usize
}

pub fn map_path(dir: &Path, key: u64) -> PathBuf {
    let k = format!("{key:016x}");
    dir.join("maps").join(&k[..2]).join(format!("{k}.vmat"))
}

struct Pack {
    dir: PathBuf,
    index: Vec<(u64, u64)>,
    /// Maps already read, shared by every texture holding them.
    loaded: Mutex<HashMap<u64, Weak<Material>>>,
}

impl Pack {
    fn open(dir: &Path) -> Option<Pack> {
        let b = std::fs::read(dir.join("index.bin")).ok()?;
        if b.get(..4)? != INDEX_MAGIC {
            return None;
        }
        let n = u32::from_le_bytes(b.get(4..8)?.try_into().ok()?) as usize;
        let body = b.get(8..8 + n * 16)?;
        let index = body
            .as_chunks::<16>()
            .0
            .iter()
            .map(|e| (u64::from_le_bytes(e[..8].try_into().unwrap()), u64::from_le_bytes(e[8..].try_into().unwrap())))
            .collect();
        Some(Pack { dir: dir.to_path_buf(), index, loaded: Default::default() })
    }

    /// The maps for `content`, else for the stock image a mod copy `content` replaced (`stock`: copy -> stock key).
    fn find(&self, content: u64, stock: &HashMap<u64, u64>) -> Option<Arc<Material>> {
        self.get(content).or_else(|| self.get(*stock.get(&content)?))
    }

    fn get(&self, content: u64) -> Option<Arc<Material>> {
        let at = self.index.binary_search_by_key(&content, |e| e.0).ok()?;
        let key = self.index[at].1;
        if let Some(m) = self.loaded.locked().get(&key).and_then(Weak::upgrade) {
            return Some(m);
        }
        let m = Arc::new(Material::parse(&std::fs::read(map_path(&self.dir, key)).ok()?)?);
        self.loaded.locked().insert(key, Arc::downgrade(&m));
        Some(m)
    }
}

/// The open pack while config `material_maps` is on (and the pack exists).
static PACK: RwLock<Option<Arc<Pack>>> = RwLock::new(None);

/// Mod image copies' stock content keys (copy -> stock), from the overlay builds read so far; None where one copy
/// (the same bytes) replaced different stock images, so it is not known whose maps it should take.
static STOCK: RwLock<Option<HashMap<u64, Option<u64>>>> = RwLock::new(None);

/// Records (copy key, stock key) pairs (dat/overlay.rs, before the file's textures are attached).
pub fn add_stock_keys(pairs: &[(u64, u64)]) {
    add_pairs(STOCK.write_locked().get_or_insert_default(), pairs);
}

fn add_pairs(map: &mut HashMap<u64, Option<u64>>, pairs: &[(u64, u64)]) {
    for &(copy, stock) in pairs {
        let e = map.entry(copy).or_insert(Some(stock));
        if *e != Some(stock) {
            *e = None;
        }
    }
}

/// The pack folder; VANA_MATERIALS points elsewhere (tests).
pub fn dir() -> PathBuf {
    std::env::var_os("VANA_MATERIALS").map_or_else(|| crate::config::data_dir().join("materials"), PathBuf::from)
}

/// Follows the setting: opens the pack when turned on (once), drops it when off. Takes effect at the next load.
pub fn set_enabled(on: bool) {
    let on = on && gpu_supported();
    let open = PACK.read_locked().is_some();
    // A missing pack is looked for once per turn on (or after `reopen`), not every frame.
    if on == open || (on && TRIED.swap(true, std::sync::atomic::Ordering::Relaxed)) {
        if !on {
            TRIED.store(false, std::sync::atomic::Ordering::Relaxed);
        }
        return;
    }
    let pack = if on {
        let p = Pack::open(&dir());
        match &p {
            Some(p) => log::info!("material maps: {} textures indexed in {}", p.index.len(), dir().display()),
            None => log::warn!("material maps: no pack in {}", dir().display()),
        }
        p.map(Arc::new)
    } else {
        None
    };
    // A pack that is missing stays "open" as None: retried on the next turn on.
    *PACK.write_locked() = pack;
}

/// Set once a turn on has looked for the pack (cleared by turning off and by `reopen`).
static TRIED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// After the pack was installed or updated: closed, and opened again by the next `set_enabled(true)`.
pub fn reopen() {
    *PACK.write_locked() = None;
    TRIED.store(false, std::sync::atomic::Ordering::Relaxed);
}

/// FFXI_MATERIAL_STRENGTH for the offscreen tools (default 1).
pub fn env_strength() -> f32 {
    std::env::var("FFXI_MATERIAL_STRENGTH").ok().and_then(|v| v.parse().ok()).unwrap_or(1.0)
}

/// FFXI_PARALLAX for the offscreen tools: the relief's depth as a share of HEIGHT_TEXELS (default 0, off).
pub fn env_parallax() -> f32 {
    std::env::var("FFXI_PARALLAX").ok().and_then(|v| v.parse().ok()).unwrap_or(0.0)
}

/// Whether a pack is open (the setting on, the GPU able to sample the maps, and the pack found).
pub fn available() -> bool {
    PACK.read_locked().is_some()
}

/// Whether the GPU samples the maps' BC5 (TEXTURE_COMPRESSION_BC: not on GL / GLES or most mobile Vulkan); set when
/// the device opens. Without it the pack stays closed and Settings shows the row as Unavailable.
static GPU_BC: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn set_gpu_support(bc: bool) {
    GPU_BC.store(bc, std::sync::atomic::Ordering::Relaxed);
    if !bc {
        *PACK.write_locked() = None;
    }
}

pub fn gpu_supported() -> bool {
    GPU_BC.load(std::sync::atomic::Ordering::Relaxed)
}

/// Parallax (ours, Enhanced Graphics): loads work out the maps' heights (`heights`). Takes effect at the next load.
static PARALLAX: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_parallax(on: bool) {
    PARALLAX.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn parallax() -> bool {
    PARALLAX.load(std::sync::atomic::Ordering::Relaxed)
}

/// Gives each texture its maps, when the pack has them (with their heights while Parallax is on).
/// Returns how many have maps (0 while the pack is closed).
pub fn attach(textures: &mut [crate::dat::zone::Texture]) -> usize {
    let Some(pack) = PACK.read_locked().clone() else { return 0 };
    let keys: Vec<u64> = textures.iter().map(|t| t.content_key()).collect();
    // The stock keys looked up first: no map file is read under the lock.
    let stock: HashMap<u64, u64> = {
        let s = STOCK.read_locked();
        keys.iter().filter_map(|k| Some((*k, (*s.as_ref()?.get(k)?)?))).collect()
    };
    let relief = parallax();
    for (t, k) in textures.iter_mut().zip(keys) {
        t.material = pack.find(k, &stock);
        if let Some(m) = t.material.as_ref().filter(|_| relief) {
            m.heights.get_or_init(|| heights(m));
        }
    }
    textures.iter().filter(|t| t.material.is_some()).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_round_trip() {
        let n = Material::chain_size(16, 8, 2);
        assert_eq!(n, 8 * 16 + 2 * 16);
        let m = Material {
            width: 16,
            height: 8,
            levels: 2,
            normal: vec![1; n],
            rough_metal: vec![2; n],
            ..Material::empty()
        };
        let back = Material::parse(&m.write()).unwrap();
        assert_eq!((back.width, back.height, back.levels), (16, 8, 2));
        assert_eq!(back.normal, m.normal);
        assert_eq!(back.rough_metal, m.rough_metal);
        // A level under 4 texels is refused.
        let bad = Material { width: 8, height: 8, levels: 3, normal: vec![], rough_metal: vec![], ..Material::empty() };
        assert!(Material::parse(&bad.write()).is_none());
    }

    /// A mod's copy of an image the pack indexed only stock (or another build's copy) for takes the stock image's maps
    /// through the overlay build's stock keys; an image the mod left alone keeps its own.
    #[test]
    fn copy_takes_stock_maps() {
        let chunk = |name: &[u8; 4], data: &[u8]| {
            let size = (16 + data.len()).div_ceil(16) * 16;
            let mut c = name.to_vec();
            c.extend_from_slice(&(0x20 | ((size / 16) as u32) << 7).to_le_bytes());
            c.extend_from_slice(&[0; 8]);
            c.extend_from_slice(data);
            c.resize(size, 0);
            c
        };
        // A 32-bit image of one colour, `side` square.
        let img = |name: &[u8; 4], side: u32, v: u8| {
            let mut d = vec![0u8; 57];
            d[0] = 0x01;
            d[1..5].copy_from_slice(name);
            d[21..25].copy_from_slice(&side.to_le_bytes());
            d[25..29].copy_from_slice(&side.to_le_bytes());
            d[31] = 32;
            d.extend(std::iter::repeat_n([v, v, v, 255], (side * side) as usize).flatten());
            chunk(name, &d)
        };
        let stock = [img(b"tex1", 4, 10), img(b"tex2", 4, 20)].concat();
        let hd = [img(b"tex1", 8, 11), img(b"tex2", 4, 20)].concat();
        let merged = crate::dat::overlay::merge(&stock, &[hd]).unwrap();
        let keys = |b: &[u8]| -> Vec<u64> {
            crate::dat::chunks(b)
                .unwrap()
                .iter()
                .map(|c| crate::dat::zone::parse_img(c.data).unwrap().content_key())
                .collect()
        };
        let (s, m) = (keys(&stock), keys(&merged));
        assert_ne!(s[0], m[0]);
        assert_eq!(s[1], m[1]);
        let pairs = crate::dat::overlay::image_stock_keys(&stock, &merged);
        assert_eq!(pairs, [(m[0], s[0])]);

        let dir = std::env::temp_dir().join(format!("vana-material-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let n = Material::chain_size(4, 4, 1);
        for (key, v) in [(1u64, 1u8), (2, 2)] {
            let m = Material {
                width: 4,
                height: 4,
                levels: 1,
                normal: vec![v; n],
                rough_metal: vec![v; n],
                ..Material::empty()
            };
            let p = map_path(&dir, key);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, m.write()).unwrap();
        }
        let mut index = vec![(s[0], 1), (s[1], 2)];
        index.sort();
        let pack = Pack { dir: dir.clone(), index, loaded: Default::default() };
        assert!(pack.find(m[0], &HashMap::new()).is_none(), "the copy is not indexed");
        let stock_of: HashMap<u64, u64> = pairs.into_iter().collect();
        assert_eq!(pack.find(m[0], &stock_of).unwrap().normal[0], 1);
        assert_eq!(pack.find(m[1], &stock_of).unwrap().normal[0], 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The heights from a normal map of a known wrapping relief come back as that relief (up to its offset and
    /// scale), with its mips down to one texel.
    #[test]
    fn heights_from_normals() {
        let (w, h) = (64usize, 32usize);
        let tau = std::f32::consts::TAU;
        // Two wrapping bumps, 3 and 2 texels high.
        let z = |x: f32, y: f32| 3.0 * (tau * x / w as f32).sin() + 2.0 * (tau * 2.0 * y / h as f32).cos();
        let rgba: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let (x, y) = ((i % w) as f32, (i / w) as f32);
                let (dx, dy) = ((z(x + 0.5, y) - z(x - 0.5, y)), (z(x, y + 0.5) - z(x, y - 0.5)));
                let k = 1.0 / (dx * dx + dy * dy + 1.0).sqrt();
                let q = |v: f32| ((v * k * 0.5 + 0.5) * 255.0 + 0.5) as u8;
                [q(-dx), q(-dy), 0, 255]
            })
            .collect();
        let mut normal = vec![0u8; texpresso::Format::Bc5.compressed_size(w, h)];
        texpresso::Format::Bc5.compress(&rgba, w, h, Default::default(), &mut normal);
        let m = Material { width: w as u32, height: h as u32, levels: 1, normal, ..Material::empty() };
        let t = heights(&m).unwrap();
        assert_eq!((t.width, t.height, t.levels), (64, 32, 7));
        assert_eq!(t.data.len(), 64 * 32 + 32 * 16 + 16 * 8 + 8 * 4 + 4 * 2 + 2 + 1);
        // The relief spans 10 texels, under HEIGHT_TEXELS: kept at its depth, the top at 255.
        let got: Vec<f32> = t.data[..w * h].iter().map(|&b| b as f32 / 255.0 * HEIGHT_TEXELS).collect();
        assert_eq!(t.data[..w * h].iter().max(), Some(&255));
        let want: Vec<f32> = (0..w * h).map(|i| z((i % w) as f32, (i / w) as f32)).collect();
        let mean = |v: &[f32]| v.iter().sum::<f32>() / v.len() as f32;
        let (mg, mw) = (mean(&got), mean(&want));
        let err = got.iter().zip(&want).map(|(g, w)| (g - mg - (w - mw)).abs()).fold(0.0, f32::max);
        assert!(err < 0.6, "heights off by {err} texels");
        // A map larger than HEIGHT_SIDE takes the mip under it; one with no level that small has none.
        let big = Material { width: 1024, height: 1024, levels: 2, ..Material::empty() };
        assert!(heights(&big).is_none());
    }

    /// One copy that replaced two different stock images takes neither's maps; seen twice for one stock image, it
    /// keeps that one's.
    #[test]
    fn shared_copy_ambiguous() {
        let mut map = HashMap::new();
        add_pairs(&mut map, &[(1, 10), (2, 20), (2, 20)]);
        add_pairs(&mut map, &[(1, 11)]);
        add_pairs(&mut map, &[(1, 10)]);
        assert_eq!(map[&1], None);
        assert_eq!(map[&2], Some(20));
    }
}
