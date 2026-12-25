//! Exact frame conversions adapted from CutBot's `src/time.rs`.
use anyhow::Context;
use serde::{Deserialize, Serialize};

pub const TICKS_PER_SECOND: i64 = 254_016_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rate {
    pub num: u32,
    pub den: u32,
}

impl Rate {
    pub fn parse(value: &str) -> Option<Self> {
        let (num, den) = value.split_once('/').unwrap_or((value, "1"));
        let (num, den) = (num.parse::<u32>().ok()?, den.parse::<u32>().ok()?);
        if num == 0 || den == 0 {
            return None;
        }
        let (mut gcd, mut rest) = (num, den);
        while rest != 0 {
            (gcd, rest) = (rest, gcd % rest);
        }
        let rate = Self { num: num / gcd, den: den / gcd };
        matches!((rate.num, rate.den), (1..=120, 1) | (24000 | 30000 | 60000 | 120000, 1001))
            .then_some(rate)
    }

    pub fn ticks(self, frames: i64) -> anyhow::Result<i64> {
        let (num, den) = self.tick_ratio()?;
        anyhow::ensure!(frames >= 0, "时间没有对齐到整数帧");
        let value = i128::from(frames).checked_mul(num).context("时间超出范围")?;
        anyhow::ensure!(value % den == 0, "时间没有对齐到整数帧");
        i64::try_from(value / den).context("时间超出范围")
    }

    pub fn whole_frames(self, ticks: i64) -> anyhow::Result<i64> {
        let (num, den) = self.tick_ratio()?;
        anyhow::ensure!(ticks >= 0, "时间不能为负数");
        let value = i128::from(ticks).checked_mul(den).context("时间超出范围")?;
        i64::try_from(value / num).context("帧数超出范围")
    }

    pub fn max_frames(self, seconds: i64) -> i64 {
        seconds * i64::from(self.num) / i64::from(self.den)
    }

    fn tick_ratio(self) -> anyhow::Result<(i128, i128)> {
        anyhow::ensure!(self.num > 0 && self.den > 0, "无效帧率");
        Ok((i128::from(TICKS_PER_SECOND) * i128::from(self.den), i128::from(self.num)))
    }

    /// FilmCraft's new-sequence command expects numeric FPS. Edits use ticks.
    pub fn native_fps(self) -> f64 {
        f64::from(self.num) / f64::from(self.den)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ntsc_stays_exact_over_longer_ranges() {
        let rate = Rate::parse("60000/2002").unwrap();
        assert_eq!(rate.ticks(1).unwrap(), 8_475_667_200);
        assert_eq!(rate.ticks(30_000).unwrap(), 1_001 * TICKS_PER_SECOND);
        assert_eq!(rate.whole_frames(rate.ticks(30_000).unwrap() - 1).unwrap(), 29_999);
        assert!(Rate::parse("0/0").is_none());
    }

    #[test]
    fn huge_ticks_report_errors_without_panicking() {
        let extreme = Rate { num: 1, den: u32::MAX };
        assert!(extreme.ticks(i64::MAX).is_err());
        assert!(extreme.ticks(1).is_err());
        assert!(Rate { num: 0, den: 1 }.whole_frames(i64::MAX).is_err());
        assert!(Rate { num: 23, den: 1 }.ticks(1).is_err());
        assert_eq!(Rate { num: 23, den: 1 }.ticks(23).unwrap(), TICKS_PER_SECOND);
    }
}
