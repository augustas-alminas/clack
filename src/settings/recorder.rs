//! Shortcut recording through a low-level keyboard hook, so every key reaches us: F13–F24
//! from macro keys (also when injected by keyboard software), Win-combos the shell would
//! take, and our own registered hotkeys. While recording, all keys are swallowed.
//!
//! The hook runs on the UI thread and only touches this module's state; it posts
//! `WM_REC` to the settings window after every change.
//!
//! Safety: a stuck hook would eat the user's keyboard. The window cancels recording when it
//! loses activation, on a timeout, and when it hides; `stop` is idempotent.

use std::cell::RefCell;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::hotkey::Hotkey;

pub const WM_REC: u32 = WM_APP + 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Pending,
    Combo(Hotkey),
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Snapshot {
    /// Modifiers held right now (for the live display).
    pub mods: HOT_KEY_MODIFIERS,
    pub outcome: Outcome,
    /// Outcome decided and every key released: safe to unhook.
    pub done: bool,
}

struct State {
    hook: HHOOK,
    target: HWND,
    /// Physical modifier keys held: LWin RWin LCtrl RCtrl LAlt RAlt LShift RShift.
    held_mods: [bool; 8],
    held_keys: Vec<u32>,
    /// The key that started recording (Enter/Space): ignore it until it is released.
    ignore: Option<u32>,
    outcome: Outcome,
}

thread_local! {
    static REC: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn mod_index(vk: u32) -> Option<usize> {
    Some(match VIRTUAL_KEY(vk as u16) {
        VK_LWIN => 0,
        VK_RWIN => 1,
        VK_LCONTROL | VK_CONTROL => 2,
        VK_RCONTROL => 3,
        VK_LMENU | VK_MENU => 4,
        VK_RMENU => 5,
        VK_LSHIFT | VK_SHIFT => 6,
        VK_RSHIFT => 7,
        _ => return None,
    })
}

impl State {
    fn mods(&self) -> HOT_KEY_MODIFIERS {
        let h = &self.held_mods;
        let mut m = HOT_KEY_MODIFIERS(0);
        if h[0] || h[1] {
            m |= MOD_WIN;
        }
        if h[2] || h[3] {
            m |= MOD_CONTROL;
        }
        if h[4] || h[5] {
            m |= MOD_ALT;
        }
        if h[6] || h[7] {
            m |= MOD_SHIFT;
        }
        m
    }

    fn on_key(&mut self, vk: u32, up: bool) {
        if let Some(i) = mod_index(vk) {
            self.held_mods[i] = !up;
            return;
        }
        if up {
            self.held_keys.retain(|k| *k != vk);
            if self.ignore == Some(vk) {
                self.ignore = None;
            }
            return;
        }
        if self.ignore == Some(vk) || self.held_keys.contains(&vk) {
            return; // auto-repeat
        }
        self.held_keys.push(vk);
        if self.outcome == Outcome::Pending {
            let mods = self.mods();
            self.outcome = if vk == VK_ESCAPE.0 as u32 && mods.0 == 0 {
                Outcome::Cancelled
            } else {
                Outcome::Combo(Hotkey::new(mods, vk))
            };
        }
    }

    fn snapshot(&self) -> Snapshot {
        let done = self.outcome != Outcome::Pending && self.held_keys.is_empty() && !self.held_mods.iter().any(|m| *m);
        Snapshot { mods: self.mods(), outcome: self.outcome, done }
    }
}

unsafe extern "system" fn hook_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let kb = &*(lp.0 as *const KBDLLHOOKSTRUCT);
        let up = matches!(wp.0 as u32, WM_KEYUP | WM_SYSKEYUP);
        let target = REC.with(|r| {
            let mut r = r.try_borrow_mut().ok()?;
            let s = r.as_mut()?;
            s.on_key(kb.vkCode, up);
            Some(s.target)
        });
        if let Some(t) = target {
            let _ = PostMessageW(Some(t), WM_REC, WPARAM(0), LPARAM(0));
            return LRESULT(1); // swallow
        }
    }
    CallNextHookEx(None, code, wp, lp)
}

/// Installs the hook. `ignore` = a key currently held that must not be recorded.
pub fn start(target: HWND, ignore: Option<u32>) -> bool {
    stop();
    unsafe {
        let hinst = GetModuleHandleW(None).ok();
        let Ok(hook) = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), hinst.map(|h| h.into()), 0) else {
            return false;
        };
        // Modifiers already held when recording starts count from the beginning.
        let mut held_mods = [false; 8];
        for (i, vk) in [VK_LWIN, VK_RWIN, VK_LCONTROL, VK_RCONTROL, VK_LMENU, VK_RMENU, VK_LSHIFT, VK_RSHIFT].iter().enumerate() {
            held_mods[i] = GetAsyncKeyState(vk.0 as i32) < 0;
        }
        REC.with(|r| {
            *r.borrow_mut() = Some(State { hook, target, held_mods, held_keys: Vec::new(), ignore, outcome: Outcome::Pending });
        });
    }
    true
}

pub fn stop() {
    REC.with(|r| {
        if let Ok(mut r) = r.try_borrow_mut() {
            if let Some(s) = r.take() {
                unsafe {
                    let _ = UnhookWindowsHookEx(s.hook);
                }
            }
        }
    });
}


pub fn snapshot() -> Option<Snapshot> {
    REC.with(|r| r.try_borrow().ok().and_then(|r| r.as_ref().map(|s| s.snapshot())))
}

/// Forgets a decided combo and keeps listening (after a rejected shortcut).
pub fn rearm() {
    REC.with(|r| {
        if let Ok(mut r) = r.try_borrow_mut() {
            if let Some(s) = r.as_mut() {
                s.outcome = Outcome::Pending;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> State {
        State {
            hook: HHOOK::default(),
            target: HWND::default(),
            held_mods: [false; 8],
            held_keys: Vec::new(),
            ignore: Some(VK_RETURN.0 as u32),
            outcome: Outcome::Pending,
        }
    }

    #[test]
    fn records_combo_then_drains() {
        let mut s = state();
        s.on_key(VK_RETURN.0 as u32, false); // auto-repeat of the starting key: ignored
        s.on_key(VK_RETURN.0 as u32, true);
        s.on_key(VK_LWIN.0 as u32, false);
        s.on_key(VK_LSHIFT.0 as u32, false);
        assert_eq!(s.snapshot().mods, MOD_WIN | MOD_SHIFT);
        s.on_key('A' as u32, false);
        let snap = s.snapshot();
        assert_eq!(snap.outcome, Outcome::Combo(crate::hotkey::parse("Win+Shift+A").unwrap()));
        assert!(!snap.done);
        s.on_key('A' as u32, true);
        s.on_key(VK_LSHIFT.0 as u32, true);
        assert!(!s.snapshot().done);
        s.on_key(VK_LWIN.0 as u32, true);
        assert!(s.snapshot().done);
    }

    #[test]
    fn bare_special_key_and_escape() {
        let mut s = state();
        s.on_key(VK_F16.0 as u32, false);
        assert_eq!(s.snapshot().outcome, Outcome::Combo(crate::hotkey::parse("F16").unwrap()));
        let mut e = state();
        e.on_key(VK_ESCAPE.0 as u32, false);
        assert_eq!(e.snapshot().outcome, Outcome::Cancelled);
        let mut c = state();
        c.on_key(VK_LCONTROL.0 as u32, false);
        c.on_key(VK_ESCAPE.0 as u32, false);
        assert_eq!(c.snapshot().outcome, Outcome::Combo(crate::hotkey::parse("Ctrl+Esc").unwrap()));
    }
}
