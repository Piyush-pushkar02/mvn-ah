//! Stuck-test / silence thresholds (pure).

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StuckCfg {
    /// max(3x recorded, recorded + 30s) with history, else 2 minutes.
    Default,
    /// `MVN_AH_STUCK_SECS=N`: one absolute threshold for everything.
    Fixed(f64),
    /// `MVN_AH_STUCK_SECS=0`
    Off,
}

impl StuckCfg {
    pub fn from_env(v: Option<&str>) -> Self {
        match v.and_then(|s| s.trim().parse::<f64>().ok()) {
            Some(n) if n <= 0.0 => StuckCfg::Off,
            Some(n) => StuckCfg::Fixed(n),
            None => StuckCfg::Default,
        }
    }

    /// Seconds after which something is considered stuck (`None` = never).
    pub fn threshold(&self, recorded: Option<f64>) -> Option<f64> {
        match self {
            StuckCfg::Off => None,
            StuckCfg::Fixed(n) => Some(*n),
            StuckCfg::Default => Some(match recorded {
                Some(r) => (3.0 * r).max(r + 30.0),
                None => 120.0,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thresholds() {
        let d = StuckCfg::Default;
        assert_eq!(d.threshold(None), Some(120.0));
        assert_eq!(d.threshold(Some(8.0)), Some(38.0));
        assert_eq!(d.threshold(Some(60.0)), Some(180.0));
        assert_eq!(StuckCfg::Fixed(3.0).threshold(Some(100.0)), Some(3.0));
        assert_eq!(StuckCfg::Off.threshold(None), None);
    }

    #[test]
    fn env_parsing() {
        assert_eq!(StuckCfg::from_env(None), StuckCfg::Default);
        assert_eq!(StuckCfg::from_env(Some("0")), StuckCfg::Off);
        assert_eq!(StuckCfg::from_env(Some("45")), StuckCfg::Fixed(45.0));
        assert_eq!(StuckCfg::from_env(Some("junk")), StuckCfg::Default);
    }
}
