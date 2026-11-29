//! 置物架条目的全局快捷键。
//!
//! 插件沙箱（QuickJS）里没有启动程序或监听键盘的能力，所以快捷键只能由本体负责。
//! 这里用低级键盘钩子（`WH_KEYBOARD_LL`，与输入法切换提示同一套 API）读取按键，
//! 命中绑定时把路径交给后台线程，用 `ShellExecuteExW` 打开——和点击置物架条目
//! 走同一个动作，所以 `.lnk`、`.exe`、文档、文件夹都适用。
//!
//! 钩子必须在有消息循环的界面线程安装：`ensure()` 由每帧入口调用，只装一次。
//! 绑定关系存在 `%APPDATA%\Daozai\shelf-keys.json`（路径 -> 快捷键文本）。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;

pub const ALT: u32 = 0x0001;
pub const CTRL: u32 = 0x0002;
pub const SHIFT: u32 = 0x0004;
pub const WIN: u32 = 0x0008;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hotkey {
    pub modifiers: u32,
    pub vk: u32,
}

impl Hotkey {
    /// 接受 `F1`、`F24`、`Ctrl+Alt+1`、`Ctrl+Shift+F2`。
    /// 单键只接受 F1–F24：其它单键会抢掉正常打字。
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        let mut parts = text.split(['+', '＋']).map(str::trim);
        let vk = Self::virtual_key(parts.next_back()?)?;
        let mut modifiers = 0u32;
        for part in parts {
            let modifier = match part.to_ascii_lowercase().as_str() {
                "alt" => ALT,
                "ctrl" | "control" => CTRL,
                "shift" => SHIFT,
                "win" | "cmd" | "super" => WIN,
                _ => return None,
            };
            if modifiers & modifier != 0 {
                return None;
            }
            modifiers |= modifier;
        }
        if modifiers == 0 && !(0x70..=0x87).contains(&vk) {
            return None;
        }
        // Alt+F4 由 Windows 用来关闭当前窗口。
        (!(modifiers == ALT && vk == 0x73)).then_some(Self { modifiers, vk })
    }

    /// 设置页的按键框收到按键时用这个转换：`Key::F5` + `Ctrl` → `Ctrl+F5`。
    /// 只接受功能键（可单按）与 A–Z / 0–9（必须带修饰键），其余一律返回 `None`。
    pub fn from_egui(key: eframe::egui::Key, modifiers: eframe::egui::Modifiers) -> Option<Self> {
        let vk = Self::virtual_key(key.name())?;
        let mut bits = 0u32;
        if modifiers.ctrl {
            bits |= CTRL;
        }
        if modifiers.alt {
            bits |= ALT;
        }
        if modifiers.shift {
            bits |= SHIFT;
        }
        // Windows 上的 Win 键在 egui 里是 mac_cmd；command 会被映射成 Ctrl，不能重复计。
        if modifiers.mac_cmd {
            bits |= WIN;
        }
        if bits == 0 && !(0x70..=0x87).contains(&vk) {
            return None;
        }
        // Alt+F4 由 Windows 用来关闭当前窗口。
        (bits != ALT || vk != 0x73).then_some(Self { modifiers: bits, vk })
    }

    fn virtual_key(key: &str) -> Option<u32> {
        let key = key.to_ascii_uppercase();
        let bytes = key.as_bytes();
        if bytes.len() == 1 && (bytes[0].is_ascii_uppercase() || bytes[0].is_ascii_digit()) {
            return Some(u32::from(bytes[0]));
        }
        let number: u32 = key.strip_prefix('F')?.parse().ok()?;
        (1..=24).contains(&number).then_some(0x6f + number)
    }

    pub fn label(self) -> String {
        let mut out = String::new();
        for (bit, name) in [(CTRL, "Ctrl"), (ALT, "Alt"), (SHIFT, "Shift"), (WIN, "Win")] {
            if self.modifiers & bit != 0 {
                out.push_str(name);
                out.push('+');
            }
        }
        if (0x70..=0x87).contains(&self.vk) {
            out.push_str(&format!("F{}", self.vk - 0x6f));
        } else {
            out.push(char::from_u32(self.vk).unwrap_or('?'));
        }
        out
    }
}

/// 当前生效的绑定：按键 -> 条目路径。
static BINDINGS: Mutex<Vec<(Hotkey, PathBuf)>> = Mutex::new(Vec::new());
/// 钩子期间按住的修饰键。
static HELD: AtomicU32 = AtomicU32::new(0);
/// 命中后待打开的路径，交给后台线程，避免在钩子回调里做耗时操作。
static QUEUE: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
static INSTALLED: AtomicBool = AtomicBool::new(false);

/// 更新绑定；内容没变时什么都不做，每帧调用也没有明显开销。
pub fn sync(keys: &BTreeMap<String, String>) {
    let mut list = Vec::new();
    for (path, spec) in keys {
        if let Some(hotkey) = Hotkey::parse(spec) {
            list.push((hotkey, PathBuf::from(path)));
        }
    }
    let mut guard = BINDINGS.lock().unwrap_or_else(|error| error.into_inner());
    if guard.len() == list.len()
        && guard
            .iter()
            .zip(list.iter())
            .all(|(old, new)| old.0 == new.0 && old.1 == new.1)
    {
        return;
    }
    *guard = list;
}

/// 每帧调用：装一次钩子，之后只读一个原子量。
pub fn ensure() {
    if INSTALLED.load(Ordering::Relaxed) {
        return;
    }
    // 测试与演示录制器不占用用户按键。
    #[cfg(all(windows, not(test), not(feature = "record")))]
    install();
}

#[cfg(any(not(windows), test, feature = "record"))]
fn install() {}

/// 判断这次按键是否命中绑定，命中就排队打开。
fn hit(vk: u32) -> Option<PathBuf> {
    let held = HELD.load(Ordering::Relaxed);
    let guard = BINDINGS.lock().unwrap_or_else(|error| error.into_inner());
    guard
        .iter()
        .find(|(hotkey, _)| hotkey.vk == vk && hotkey.modifiers == held)
        .map(|(_, path)| path.clone())
}

fn enqueue(path: PathBuf) {
    if !path.exists() {
        return;
    }
    let mut queue = QUEUE.lock().unwrap_or_else(|error| error.into_inner());
    // 连按同一个键时排一次就够了。
    if !queue.iter().any(|item| item == &path) {
        queue.push(path);
    }
}

fn modifier_bit(vk: u32) -> Option<u32> {
    match vk {
        // 左右 Ctrl、Alt、Shift 与两个 Win 键。
        0x11 | 0xa2 | 0xa3 => Some(CTRL),
        0x12 | 0xa4 | 0xa5 => Some(ALT),
        0x10 | 0xa0 | 0xa1 => Some(SHIFT),
        0x5b | 0x5c => Some(WIN),
        _ => None,
    }
}

#[cfg(not(windows))]
fn launch(_path: &std::path::Path) {}

#[cfg(all(windows, not(test), not(feature = "record")))]
fn install() {
    use windows::Win32::Foundation::HINSTANCE;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::*;
    if INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(drain);
    unsafe {
        let Ok(module) = GetModuleHandleW(None) else {
            return;
        };
        // 与输入法切换提示用的是同一套低级键盘钩子；装不上就不再重试，避免每帧起线程。
        let _ = SetWindowsHookExW(WH_KEYBOARD_LL, Some(on_key), HINSTANCE(module.0), 0);
    }
}

#[cfg(windows)]
unsafe extern "system" fn on_key(
    code: i32,
    wp: windows::Win32::Foundation::WPARAM,
    lp: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, KBDLLHOOKSTRUCT, LLKHF_INJECTED, WM_KEYDOWN, WM_SYSKEYDOWN,
    };
    if code == 0 {
        let event = &*(lp.0 as *const KBDLLHOOKSTRUCT);
        if !event.flags.contains(LLKHF_INJECTED) {
            let down = matches!(wp.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
            let vk = event.vkCode;
            if let Some(bit) = modifier_bit(vk) {
                let held = HELD.load(Ordering::Relaxed);
                HELD.store(if down { held | bit } else { held & !bit }, Ordering::Relaxed);
            } else if down {
                if let Some(path) = hit(vk) {
                    enqueue(path);
                    // 命中就把这次按键吞掉，避免同时触发浏览器帮助之类的同名快捷键。
                    return windows::Win32::Foundation::LRESULT(1);
                }
            }
        }
    }
    CallNextHookEx(None, code, wp, lp)
}

/// 后台线程：取出排队的路径并打开，钩子回调里不做耗时操作。
#[cfg(windows)]
fn drain() {
    use std::time::Duration;
    // 打开文件要经过 Shell，后台线程先按单线程套间初始化一次。
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
        );
    }
    loop {
        let batch: Vec<PathBuf> = {
            let mut queue = QUEUE.lock().unwrap_or_else(|error| error.into_inner());
            std::mem::take(&mut *queue)
        };
        if batch.is_empty() {
            std::thread::sleep(Duration::from_millis(25));
            continue;
        }
        for path in batch {
            launch(&path);
        }
    }
}

/// 用资源管理器的方式打开：`.lnk`、`.exe`、文档、文件夹都适用。
#[cfg(windows)]
fn launch(path: &std::path::Path) {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::{ShellExecuteExW, SHELLEXECUTEINFOW, SEE_MASK_FLAG_NO_UI};
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_FLAG_NO_UI,
        lpVerb: windows::core::w!("open"),
        lpFile: PCWSTR(wide.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe {
        let _ = ShellExecuteExW(&mut info);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn function_keys_can_be_used_alone() {
        assert_eq!(Hotkey::parse("F1").unwrap().vk, 0x70);
        assert_eq!(Hotkey::parse(" f12 ").unwrap().vk, 0x7b);
        assert_eq!(Hotkey::parse("F24").unwrap().vk, 0x87);
        assert_eq!(Hotkey::parse("F25"), None);
    }

    #[test]
    fn combinations_need_a_modifier_or_a_function_key() {
        let hotkey = Hotkey::parse("ctrl ＋ alt + 1").unwrap();
        assert_eq!(hotkey.modifiers, CTRL | ALT);
        assert_eq!(hotkey.vk, u32::from(b'1'));
        assert_eq!(Hotkey::parse("Shift+A").unwrap().modifiers, SHIFT);
        for invalid in ["", "A", "1", "Ctrl+", "Ctrl+Ctrl+A", "Alt+F4", "Hyper+A", "Ctrl+空格"] {
            assert!(Hotkey::parse(invalid).is_none(), "{invalid}");
        }
    }

    #[test]
    fn labels_round_trip_through_parse() {
        for text in ["F1", "Ctrl+Alt+1", "Ctrl+Shift+F2", "Win+F8"] {
            let hotkey = Hotkey::parse(text).unwrap();
            assert_eq!(Hotkey::parse(&hotkey.label()).unwrap(), hotkey, "{text}");
        }
        assert_eq!(Hotkey::parse("ctrl+alt+f9").unwrap().label(), "Ctrl+Alt+F9");
    }

    #[test]
    fn bindings_only_match_the_exact_modifier_set() {
        sync(&BTreeMap::from([(r"C:\demo.lnk".to_string(), "Ctrl+Alt+1".to_string())]));
        HELD.store(CTRL | ALT, Ordering::Relaxed);
        assert!(hit(u32::from(b'1')).is_some(), "Ctrl+Alt+1 应命中");
        assert!(hit(u32::from(b'2')).is_none(), "别的键不应命中");
        HELD.store(CTRL, Ordering::Relaxed);
        assert!(hit(u32::from(b'1')).is_none(), "少按 Alt 不应命中");
        HELD.store(0, Ordering::Relaxed);
        sync(&BTreeMap::new());
    }
}
