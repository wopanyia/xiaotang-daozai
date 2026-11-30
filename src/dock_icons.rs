//! Dock 用的大图标：走 shell 的 160 px 图标，后台线程加载，不阻塞界面。
//!
//! 和置物架的 `icons` 分开：置物架要的是内容缩略图（96 px），Dock 要的是
//! 程序图标，尺寸更大、只认图标，所以单独一份缓存，互不影响。

use eframe::egui::{self, ColorImage};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender};

/// 取图标的尺寸：最大值放大后的物理像素也不糊。
const ICON_PX: i32 = 160;
/// 失败时的系统小图标尺寸。
const FALLBACK_PX: i32 = 48;
/// 缓存条数上限：Dock 一般十几个，取 40 足够来回试。
const MAX_ENTRIES: usize = 40;

pub(crate) struct Icons {
    entries: HashMap<PathBuf, (Option<egui::TextureHandle>, u64)>,
    pending: HashSet<PathBuf>,
    worker: Option<(SyncSender<PathBuf>, Receiver<(PathBuf, Option<ColorImage>)>)>,
    generation: u64,
}

impl Default for Icons {
    fn default() -> Self {
        Self { entries: HashMap::new(), pending: HashSet::new(), worker: None, generation: 0 }
    }
}

impl Icons {
    /// 换窗口或改倍率后纹理失效，整体丢弃重新取。
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.pending.clear();
    }

    fn start(&mut self, ctx: egui::Context) {
        let (tx, requests) = mpsc::sync_channel::<PathBuf>(6);
        let (results, rx) = mpsc::sync_channel::<(PathBuf, Option<ColorImage>)>(6);
        std::thread::Builder::new()
            .name("daozai-dock-icons".into())
            .spawn(move || {
                #[cfg(windows)]
                let initialized = unsafe {
                    windows::Win32::System::Com::CoInitializeEx(
                        None,
                        windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
                    )
                    .is_ok()
                };
                while let Ok(path) = requests.recv() {
                    let image = load_icon(&path);
                    if results.send((path, image)).is_err() {
                        break;
                    }
                    ctx.request_repaint();
                }
                #[cfg(windows)]
                if initialized {
                    unsafe { windows::Win32::System::Com::CoUninitialize() };
                }
            })
            .ok();
        self.worker = Some((tx, rx));
    }

    /// `None` = 还在加载；`Some(None)` = 取不到图标，界面改用首字母块。
    pub(crate) fn get(&mut self, ctx: &egui::Context, path: &Path) -> Option<Option<egui::TextureHandle>> {
        if self.worker.is_none() {
            self.start(ctx.clone());
        }
        let (tx, rx) = self.worker.as_ref().unwrap();
        while let Ok((path, loaded)) = rx.try_recv() {
            if !self.pending.remove(&path) {
                continue;
            }
            if self.entries.len() >= MAX_ENTRIES {
                if let Some(oldest) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, (_, used))| *used)
                    .map(|(path, _)| path.clone())
                {
                    self.entries.remove(&oldest);
                }
            }
            let texture = loaded.map(|image| {
                ctx.load_texture(format!("dock:{}", path.display()), image, egui::TextureOptions::LINEAR)
            });
            self.entries.insert(path, (texture, self.generation));
        }
        self.generation = self.generation.wrapping_add(1);
        if let Some((texture, used)) = self.entries.get_mut(path) {
            *used = self.generation;
            return Some(texture.clone());
        }
        if !self.pending.contains(path) && tx.try_send(path.to_path_buf()).is_ok() {
            self.pending.insert(path.to_path_buf());
        }
        None
    }
}

#[cfg(windows)]
fn load_icon(path: &Path) -> Option<ColorImage> {
    use windows::Win32::UI::Shell::SIIGBF_ICONONLY;
    if !path.exists() {
        return None;
    }
    // 只认图标：程序要的是它自己的招牌，不是文档缩略图。
    if let Some((w, h, px)) = shell_image(path, ICON_PX, SIIGBF_ICONONLY) {
        return to_image(w, h, px, ICON_PX as u32);
    }
    small_icon(path)
}

#[cfg(not(windows))]
fn load_icon(_path: &Path) -> Option<ColorImage> {
    None
}

#[cfg(windows)]
fn to_image(width: usize, height: usize, pixels: Vec<u8>, limit: u32) -> Option<ColorImage> {
    let image = image::RgbaImage::from_raw(width as u32, height as u32, pixels)?;
    let image = image::DynamicImage::ImageRgba8(image).thumbnail(limit, limit).to_rgba8();
    Some(ColorImage::from_rgba_premultiplied(
        [image.width() as usize, image.height() as usize],
        image.as_raw(),
    ))
}

#[cfg(windows)]
fn shell_image(
    path: &Path,
    size: i32,
    flags: windows::Win32::UI::Shell::SIIGBF,
) -> Option<(usize, usize, Vec<u8>)> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::Graphics::Gdi::{
        DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
        DIB_RGB_COLORS, HGDIOBJ,
    };
    use windows::Win32::UI::Shell::{IShellItemImageFactory, SHCreateItemFromParsingName};

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    unsafe {
        let factory: IShellItemImageFactory = SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None).ok()?;
        let hbmp = factory.GetImage(SIZE { cx: size, cy: size }, flags).ok()?;
        let mut bm = BITMAP::default();
        let got = GetObjectW(
            HGDIOBJ(hbmp.0),
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut bm as *mut BITMAP as *mut core::ffi::c_void),
        );
        let (w, h) = (bm.bmWidth, bm.bmHeight.abs());
        if got == 0 || w <= 0 || h <= 0 || w > 2048 || h > 2048 {
            let _ = DeleteObject(HGDIOBJ(hbmp.0));
            return None;
        }
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut px = vec![0u8; (w * h * 4) as usize];
        let dc = GetDC(None);
        let lines = GetDIBits(
            dc,
            hbmp,
            0,
            h as u32,
            Some(px.as_mut_ptr() as *mut core::ffi::c_void),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        ReleaseDC(None, dc);
        let _ = DeleteObject(HGDIOBJ(hbmp.0));
        if lines == 0 {
            return None;
        }
        // BGRA（预乘）→ RGBA；不透明图标 alpha 全 0，按不透明算。
        let opaque = px.chunks_exact(4).all(|p| p[3] == 0);
        for p in px.chunks_exact_mut(4) {
            p.swap(0, 2);
            if opaque {
                p[3] = 255;
            }
        }
        Some((w as usize, h as usize, px))
    }
}

#[cfg(windows)]
fn small_icon(path: &Path) -> Option<ColorImage> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HGDIOBJ,
    };
    use windows::Win32::UI::Shell::{SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON};
    use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, DrawIconEx, DI_NORMAL};

    let size = FALLBACK_PX;
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    let mut info = SHFILEINFOW::default();
    let ok = unsafe {
        SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            Default::default(),
            Some(&mut info),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON,
        )
    };
    if ok == 0 || info.hIcon.is_invalid() {
        return None;
    }
    let icon = info.hIcon;
    let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
    let rgba = unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            let _ = DestroyIcon(icon);
            return None;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size,
                biHeight: -size,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0);
        let mut out = None;
        if let Ok(bmp) = bmp {
            if !bits.is_null() {
                let old = SelectObject(dc, HGDIOBJ(bmp.0));
                let _ = DrawIconEx(dc, 0, 0, icon, size, size, 0, None, DI_NORMAL);
                SelectObject(dc, old);
                let n = (size * size) as usize;
                let src = std::slice::from_raw_parts(bits as *const u8, n * 4);
                out = Some(src.to_vec());
            }
            let _ = DeleteObject(HGDIOBJ(bmp.0));
        }
        let _ = DeleteDC(dc);
        let _ = DestroyIcon(icon);
        out
    };
    let mut src = rgba?;
    for px in src.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    to_image(size as usize, size as usize, src, FALLBACK_PX as u32)
}
