//! 蓋の開閉、内蔵ディスプレイの明るさ、外部ディスプレイの有無から、画面がすべて消えているかを判定する。
//!
//! 蓋の状態は `ioreg` が表示する IOPMrootDomain の `AppleClamshellState` から読む。
//! 外部ディスプレイは CoreGraphics のオンラインディスプレイ一覧に、内蔵以外があるかで判定する。
//! 内蔵ディスプレイの明るさは、公開APIがないため非公開の DisplayServices から読む。

use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::OnceLock;

use crate::command;

const IOREG: &str = "/usr/sbin/ioreg";
const MAX_DISPLAYS: usize = 32;
const DISPLAY_SERVICES: &CStr =
    c"/System/Library/PrivateFrameworks/DisplayServices.framework/DisplayServices";
/// 消灯とみなす明るさの上限。キー操作の最小刻み（1/64）より十分小さく、浮動小数点の誤差だけを吸収する。
const BRIGHTNESS_OFF_MAX: f32 = 0.001;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LidState {
    Closed,
    Open,
    Unknown,
}

/// `ioreg -r -k AppleClamshellState -d 1` の出力から `"AppleClamshellState" = Yes|No` の行を探す。
pub fn parse_clamshell_state(output: &str) -> LidState {
    for line in output.lines() {
        let Some((key, value)) = line.trim_start_matches([' ', '\t', '|']).split_once('=') else {
            continue;
        };
        if key.trim() != "\"AppleClamshellState\"" {
            continue;
        }
        return match value.trim() {
            "Yes" => LidState::Closed,
            "No" => LidState::Open,
            _ => LidState::Unknown,
        };
    }
    LidState::Unknown
}

pub fn current_lid_state() -> LidState {
    match command::run(IOREG, &["-r", "-k", "AppleClamshellState", "-d", "1"]) {
        Ok(output) if output.success => parse_clamshell_state(&output.stdout),
        _ => LidState::Unknown,
    }
}

/// 蓋の状態、外部ディスプレイの有無、内蔵ディスプレイの明るさ（0.0〜1.0）から、
/// 画面がすべて消えているかを判定する。
///
/// 判定できないときは `None` を返す。蓋が開いていて明るさが不明なら、画面は点いているとみなす。
/// 明るさを読めない環境でも、蓋を開けたときにミュートを解除できるようにするため。
pub fn all_screens_off(
    lid: LidState,
    has_external_display: Option<bool>,
    builtin_brightness: Option<f32>,
) -> Option<bool> {
    let is_builtin_off = match lid {
        LidState::Closed => true,
        LidState::Open => builtin_brightness.is_some_and(|value| value <= BRIGHTNESS_OFF_MAX),
        LidState::Unknown => return None,
    };
    if !is_builtin_off {
        return Some(false);
    }
    has_external_display.map(|has_external| !has_external)
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGGetOnlineDisplayList(max_displays: u32, displays: *mut u32, count: *mut u32) -> i32;
    fn CGDisplayIsBuiltin(display: u32) -> u32;
    fn CGDisplayVendorNumber(display: u32) -> u32;
    fn CGDisplayModelNumber(display: u32) -> u32;
}

/// 実物の外部ディスプレイか。
///
/// 蓋を閉じたまま外部ディスプレイが外れる（電源を切った場合を含む）と、macOSは画面が1枚もない状態を
/// 避けるため、vendor `unkn`・model `virt` の仮想ディスプレイを加える。画面は点いていないので数えない。
fn is_real_external(is_builtin: bool, vendor: u32, model: u32) -> bool {
    const PLACEHOLDER_VENDOR: u32 = u32::from_be_bytes(*b"unkn");
    const PLACEHOLDER_MODEL: u32 = u32::from_be_bytes(*b"virt");
    !is_builtin && (vendor, model) != (PLACEHOLDER_VENDOR, PLACEHOLDER_MODEL)
}

/// オンラインのディスプレイIDの一覧。取得できなければ `None`。
fn online_displays() -> Option<Vec<u32>> {
    let mut displays = [0u32; MAX_DISPLAYS];
    let mut count = 0u32;
    // SAFETY: 配列の要素数を上限として渡し、書き込まれた件数だけを読む。
    let error =
        unsafe { CGGetOnlineDisplayList(MAX_DISPLAYS as u32, displays.as_mut_ptr(), &mut count) };
    (error == 0).then(|| displays[..(count as usize).min(MAX_DISPLAYS)].to_vec())
}

/// 実物の外部ディスプレイがつながっているか。一覧を取得できなければ `None`。
pub fn has_external_display() -> Option<bool> {
    // SAFETY: 一覧で得たディスプレイIDを渡すだけで、ポインタは扱わない。
    Some(online_displays()?.into_iter().any(|id| unsafe {
        is_real_external(
            CGDisplayIsBuiltin(id) != 0,
            CGDisplayVendorNumber(id),
            CGDisplayModelNumber(id),
        )
    }))
}

unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

type GetBrightness = unsafe extern "C" fn(display: u32, brightness: *mut f32) -> i32;

/// DisplayServices の明るさ取得関数。非公開APIがなくなっても起動できるよう、リンクせず実行時に探す。
fn get_brightness_fn() -> Option<GetBrightness> {
    const RTLD_LAZY: c_int = 1;
    static FUNCTION: OnceLock<Option<GetBrightness>> = OnceLock::new();
    *FUNCTION.get_or_init(|| {
        // SAFETY: NUL終端の文字列を渡し、nullでないときだけ使う。ハンドルは閉じないので関数は有効であり続ける。
        unsafe {
            let handle = dlopen(DISPLAY_SERVICES.as_ptr(), RTLD_LAZY);
            if handle.is_null() {
                return None;
            }
            let symbol = dlsym(handle, c"DisplayServicesGetBrightness".as_ptr());
            (!symbol.is_null()).then(|| std::mem::transmute::<*mut c_void, GetBrightness>(symbol))
        }
    })
}

/// 内蔵ディスプレイの明るさ（0.0〜1.0）。内蔵ディスプレイがないか、読み取れなければ `None`。
pub fn builtin_brightness() -> Option<f32> {
    let get_brightness = get_brightness_fn()?;
    // SAFETY: 一覧で得たディスプレイIDを渡すだけで、ポインタは扱わない。
    let builtin = online_displays()?
        .into_iter()
        .find(|&id| unsafe { CGDisplayIsBuiltin(id) } != 0)?;
    let mut brightness = 0f32;
    // SAFETY: 書き込み先は有効な `f32` で、戻り値が0（成功）のときだけ値を使う。
    let error = unsafe { get_brightness(builtin, &mut brightness) };
    (error == 0).then_some(brightness)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "+-o IOPMrootDomain  <class IOPMrootDomain, id 0x100000239>\n  |   \"AppleClamshellCausesSleep\" = Yes\n  |   \"AppleClamshellState\" = No\n";

    #[test]
    fn no_is_open() {
        assert_eq!(parse_clamshell_state(SAMPLE), LidState::Open);
    }

    #[test]
    fn yes_is_closed() {
        let output = "  |   \"AppleClamshellState\" = Yes\n";
        assert_eq!(parse_clamshell_state(output), LidState::Closed);
    }

    #[test]
    fn causes_sleep_is_not_mistaken_for_state() {
        let output = "  |   \"AppleClamshellCausesSleep\" = Yes\n";
        assert_eq!(parse_clamshell_state(output), LidState::Unknown);
    }

    #[test]
    fn missing_key_is_unknown() {
        assert_eq!(parse_clamshell_state(""), LidState::Unknown);
    }

    #[test]
    fn unexpected_value_is_unknown() {
        let output = "  |   \"AppleClamshellState\" = 1\n";
        assert_eq!(parse_clamshell_state(output), LidState::Unknown);
    }

    #[test]
    fn real_external_cases() {
        let cases = [
            (true, 1552, 41042, false),               // 内蔵
            (false, 4268, 53576, true),               // 外部（DELL P2423DE）
            (false, 0x756e_6b6e, 0x7669_7274, false), // 画面がないときの仮想ディスプレイ
            (false, 0x756e_6b6e, 1, true),            // ベンダー不明の実物
        ];
        for (is_builtin, vendor, model, expected) in cases {
            assert_eq!(
                is_real_external(is_builtin, vendor, model),
                expected,
                "builtin={is_builtin} vendor={vendor:#x} model={model:#x}"
            );
        }
    }

    /// 非公開APIを実際に呼び、シグネチャのずれで範囲外の値が返らないことを確かめる。
    /// 内蔵ディスプレイがない環境では `None` になるため、値があるときだけ調べる。
    #[test]
    fn builtin_brightness_is_in_range() {
        if let Some(value) = builtin_brightness() {
            assert!((0.0..=1.0).contains(&value), "brightness={value}");
        }
    }

    #[test]
    fn screens_off_cases() {
        use LidState::{Closed, Open, Unknown};
        let cases = [
            // (蓋, 外部ディスプレイ, 内蔵の明るさ, 期待)
            (Open, Some(false), Some(0.5), Some(false)),
            (Open, Some(true), Some(0.5), Some(false)),
            (Open, None, Some(0.5), Some(false)),
            (Open, Some(false), Some(0.0), Some(true)), // 蓋を開けたまま明るさゼロ
            (Open, Some(false), Some(1.0 / 64.0), Some(false)), // 最小刻みの明るさは点灯
            (Open, Some(true), Some(0.0), Some(false)), // 外部ディスプレイは点いている
            (Open, None, Some(0.0), None),
            (Open, Some(false), None, Some(false)), // 明るさが不明なら点灯とみなす
            (Closed, Some(false), None, Some(true)), // 蓋閉じ・外部ディスプレイなし
            (Closed, Some(false), Some(0.5), Some(true)), // 蓋閉じ中の明るさは見ない
            (Closed, Some(true), None, Some(false)), // クラムシェルモード
            (Closed, None, None, None),
            (Unknown, Some(false), Some(0.0), None),
        ];
        for (lid, external, brightness, expected) in cases {
            assert_eq!(
                all_screens_off(lid, external, brightness),
                expected,
                "{lid:?} {external:?} {brightness:?}"
            );
        }
    }
}
