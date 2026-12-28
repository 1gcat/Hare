// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! 系统动态时区转换、周首日与短日期格式顺序查询模块。
//!
//! 供 `filesearch-daemon` 构造与 Everything 1.5 一致的本地日期时间查询上下文（`LocalClock`）。

use core::ptr::null;

use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows_sys::Win32::Globalization::{
    GetLocaleInfoEx, LOCALE_IDATE, LOCALE_IFIRSTDAYOFWEEK, LOCALE_RETURN_NUMBER,
};
use windows_sys::Win32::System::Time::{
    DYNAMIC_TIME_ZONE_INFORMATION, FileTimeToSystemTime, GetDynamicTimeZoneInformation,
    SystemTimeToFileTime, SystemTimeToTzSpecificLocalTimeEx, TIME_ZONE_ID_INVALID,
    TzSpecificLocalTimeToSystemTimeEx,
};

use crate::error::{WinError, last_error};

/// 1 毫秒包含的 FILETIME 刻数（每刻 100 ns）。
const TICKS_PER_MS: i64 = 10_000;

/// 系统动态时区快照（包含逐年夏令时规则），用于 UTC 与本地壁钟 `FILETIME` 间的精确互转。
///
/// 供 `filesearch-daemon` 的 `LocalClock` 实现使用。
#[derive(Clone, Copy)]
pub struct TimeZone {
    /// Win32 动态时区配置结构体。
    info: DYNAMIC_TIME_ZONE_INFORMATION,
}

impl TimeZone {
    /// 读取当前系统生效的动态时区配置（`GetDynamicTimeZoneInformation`）。
    ///
    /// 失败时返回 [`WinError`]。
    pub fn current() -> Result<Self, WinError> {
        let mut info = DYNAMIC_TIME_ZONE_INFORMATION::default();
        // SAFETY: `info` 为栈上可写结构体。
        if unsafe { GetDynamicTimeZoneInformation(&mut info) } == TIME_ZONE_ID_INVALID {
            return Err(last_error("GetDynamicTimeZoneInformation"));
        }
        Ok(Self { info })
    }

    /// 将 UTC `FILETIME` 刻数转换为当前时区的本地壁钟 `FILETIME` 刻数；超出 `SYSTEMTIME` 范围时返回 `None`。
    pub fn local_from_utc(&self, utc: i64) -> Option<i64> {
        if let Some(bias) = self.fixed_bias() {
            return shifted(utc, -bias);
        }
        let (whole, below_ms) = split_ms(utc)?;
        let mut local = SYSTEMTIME::default();
        // SAFETY: `self.info`、`whole` 为只读有效引用，`local` 为有效输出结构体。
        let ok = unsafe { SystemTimeToTzSpecificLocalTimeEx(&self.info, &whole, &mut local) };
        if ok == 0 {
            return None;
        }
        from_system_time(&local)?.checked_add(below_ms)
    }

    /// 将本地壁钟 `FILETIME` 刻数转换为 UTC `FILETIME` 刻数；超出 `SYSTEMTIME` 范围时返回 `None`。
    pub fn utc_from_local(&self, local: i64) -> Option<i64> {
        if let Some(bias) = self.fixed_bias() {
            return shifted(local, bias);
        }
        let (whole, below_ms) = split_ms(local)?;
        let mut utc = SYSTEMTIME::default();
        // SAFETY: `self.info`、`whole` 为只读有效引用，`utc` 为有效输出结构体。
        let ok = unsafe { TzSpecificLocalTimeToSystemTimeEx(&self.info, &whole, &mut utc) };
        if ok == 0 {
            return None;
        }
        from_system_time(&utc)?.checked_add(below_ms)
    }

    /// 当系统关闭自动夏令时时返回固定 UTC 偏移（单位：100ns 刻），否则返回 `None` 走动态规则。
    fn fixed_bias(&self) -> Option<i64> {
        (self.info.DynamicDaylightTimeDisabled != 0)
            .then(|| i64::from(self.info.Bias) * 60 * 10_000_000)
    }
}

fn shifted(ticks: i64, delta: i64) -> Option<i64> {
    split_ms(ticks)?;
    let moved = ticks.checked_add(delta)?;
    split_ms(moved)?;
    Some(moved)
}

/// 将非负 Windows `FILETIME` 刻数拆分为 `SYSTEMTIME`（整毫秒）与亚毫秒余数刻。
///
/// 参数：`ticks` 为待拆分的 100 ns 刻数（负值或超出 Win32 `FileTimeToSystemTime` 范围返回 `None`）。
/// 返回：`Some((time, below_ms))`（`0 <= below_ms < TICKS_PER_MS`），非法或溢出输入返回 `None`。
fn split_ms(ticks: i64) -> Option<(SYSTEMTIME, i64)> {
    if ticks < 0 {
        return None;
    }
    let below_ms = ticks.checked_rem_euclid(TICKS_PER_MS)?;
    let whole_ticks = ticks.checked_sub(below_ms)?;
    let whole = u64::try_from(whole_ticks).ok()?;
    let file = FILETIME {
        dwLowDateTime: whole as u32,
        dwHighDateTime: (whole >> 32) as u32,
    };
    let mut time = SYSTEMTIME::default();
    // SAFETY: `file` 与 `time` 均为栈上有效局部变量。
    if unsafe { FileTimeToSystemTime(&file, &mut time) } == 0 {
        return None;
    }
    Some((time, below_ms))
}

fn from_system_time(time: &SYSTEMTIME) -> Option<i64> {
    let mut file = FILETIME::default();
    // SAFETY: `time` 与 `file` 均为有效结构体引用。
    if unsafe { SystemTimeToFileTime(time, &mut file) } == 0 {
        return None;
    }
    i64::try_from((u64::from(file.dwHighDateTime) << 32) | u64::from(file.dwLowDateTime)).ok()
}

/// 读取当前账号区域设置中的每周第一天（`LOCALE_IFIRSTDAYOFWEEK`：0=周一 .. 6=周日），失败回退 0。
pub fn first_day_of_week() -> u8 {
    match locale_number(LOCALE_IFIRSTDAYOFWEEK) {
        Some(day @ 0..=6) => day as u8,
        _ => 0,
    }
}

/// 读取当前账号区域设置中的短日期顺序（`LOCALE_IDATE`：0=月/日/年，1=日/月/年，2=年/月/日），失败回退 0。
pub fn short_date_order() -> u8 {
    match locale_number(LOCALE_IDATE) {
        Some(order @ 0..=2) => order as u8,
        _ => 0,
    }
}

fn locale_number(field: u32) -> Option<u32> {
    let mut value: u32 = 0;
    // SAFETY: 指定 `LOCALE_RETURN_NUMBER` 时内核向对齐的 `u32` 写入 1 个 DWORD（2 个 UTF-16 单元），传 null 查询默认区域。
    let written = unsafe {
        GetLocaleInfoEx(
            null(),
            field | LOCALE_RETURN_NUMBER,
            (&raw mut value).cast(),
            2,
        )
    };
    (written > 0).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Storage::FileSystem::FileTimeToLocalFileTime;
    use windows_sys::Win32::System::Time::EnumDynamicTimeZoneInformation;

    fn ft(text: &str) -> i64 {
        let n = |range: core::ops::Range<usize>| text[range].parse::<u16>().unwrap();
        let time = SYSTEMTIME {
            wYear: n(0..4),
            wMonth: n(5..7),
            wDay: n(8..10),
            wHour: n(11..13),
            wMinute: n(14..16),
            ..SYSTEMTIME::default()
        };
        from_system_time(&time).unwrap()
    }

    fn named(key: &str) -> TimeZone {
        for index in 0.. {
            let mut info = DYNAMIC_TIME_ZONE_INFORMATION::default();
            // SAFETY: 枚举系统动态时区列表，超出末尾返回非零。
            if unsafe { EnumDynamicTimeZoneInformation(index, &mut info) } != 0 {
                break;
            }
            let len = info
                .TimeZoneKeyName
                .iter()
                .position(|&u| u == 0)
                .unwrap_or(128);
            if String::from_utf16_lossy(&info.TimeZoneKeyName[..len]) == key {
                return TimeZone { info };
            }
        }
        panic!("no time zone {key}");
    }

    #[test]
    fn eastern_midnights_follow_each_years_rules() {
        let eastern = named("Eastern Standard Time");
        for (local, utc) in [
            ("2026-03-08T00:00", "2026-03-08T05:00"),
            ("2026-03-09T00:00", "2026-03-09T04:00"),
            ("2026-11-01T00:00", "2026-11-01T04:00"),
            ("2026-11-02T00:00", "2026-11-02T05:00"),
            ("2006-03-13T00:00", "2006-03-13T05:00"),
            ("2006-04-03T00:00", "2006-04-03T04:00"),
        ] {
            assert_eq!(eastern.utc_from_local(ft(local)), Some(ft(utc)), "{local}");
            assert_eq!(eastern.local_from_utc(ft(utc)), Some(ft(local)), "{utc}");
        }
        let t = ft("2026-07-01T12:00") + 1_234;
        assert_eq!(
            eastern.local_from_utc(t).map(|l| l - t),
            Some(-4 * 36_000_000_000)
        );
        assert_eq!(eastern.utc_from_local(t - 4 * 36_000_000_000), Some(t));
        assert_eq!(eastern.local_from_utc(-1), None);
        assert_eq!(eastern.utc_from_local(i64::MAX), None);
    }

    #[test]
    fn a_zone_without_automatic_daylight_saving_keeps_its_standard_offset() {
        let mut eastern = named("Eastern Standard Time");
        eastern.info.DynamicDaylightTimeDisabled = 1;
        assert_eq!(
            eastern.local_from_utc(ft("2026-07-01T12:00")),
            Some(ft("2026-07-01T07:00"))
        );
        assert_eq!(
            eastern.utc_from_local(ft("2026-07-01T00:00")),
            Some(ft("2026-07-01T05:00"))
        );
        assert_eq!(eastern.local_from_utc(-1), None);
    }

    #[test]
    fn the_current_zone_agrees_with_the_file_system_now() {
        let zone = TimeZone::current().unwrap();
        let since_1970 = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let now = ft("1970-01-01T00:00") + i64::try_from(since_1970.as_nanos() / 100).unwrap();
        let utc = FILETIME {
            dwLowDateTime: now as u32,
            dwHighDateTime: (now >> 32) as u32,
        };
        let mut local = FILETIME::default();
        // SAFETY: `utc` 与 `local` 为栈上有效 `FILETIME`。
        assert_ne!(unsafe { FileTimeToLocalFileTime(&utc, &mut local) }, 0);
        let local = (i64::from(local.dwHighDateTime) << 32) | i64::from(local.dwLowDateTime);
        assert_eq!(zone.local_from_utc(now), Some(local));
        assert!(first_day_of_week() <= 6);
        assert!(short_date_order() <= 2);
    }

    #[test]
    fn split_ms_and_timezone_reject_i64_min_and_negative_ticks_without_underflow() {
        assert!(split_ms(i64::MIN).is_none());
        assert!(split_ms(i64::MIN + 4_191).is_none());
        assert!(split_ms(-1).is_none());

        let (epoch_time, epoch_rem) = split_ms(0).expect("FILETIME 0 must map to 1601-01-01");
        assert_eq!(epoch_time.wYear, 1601);
        assert_eq!(epoch_time.wMonth, 1);
        assert_eq!(epoch_time.wDay, 1);
        assert_eq!(epoch_rem, 0);

        let eastern = named("Eastern Standard Time");
        assert_eq!(eastern.local_from_utc(i64::MIN), None);
        assert_eq!(eastern.utc_from_local(i64::MIN), None);
        assert_eq!(eastern.local_from_utc(i64::MIN + 4_191), None);
        assert_eq!(eastern.utc_from_local(i64::MIN + 4_191), None);

        let mut fixed = eastern;
        fixed.info.DynamicDaylightTimeDisabled = 1;
        assert_eq!(fixed.local_from_utc(i64::MIN), None);
        assert_eq!(fixed.utc_from_local(i64::MIN + 4_191), None);
    }
}
