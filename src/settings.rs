//! Every environment variable the collector reads, as published in `why/contracts/settings.json`.

pub(crate) struct Setting<D> {
    pub(crate) name: &'static str,
    pub(crate) default: D,
}

/// Stands in the place of a default for a setting without one.
pub(crate) struct Required;

/// Stands in the place of a default for a required setting whose value is a secret.
pub(crate) struct RequiredSecret;

/// Declares the settings and, for the test, their list, so that none can be left out of it.
/// The compiler reports a setting that nothing reads.
macro_rules! settings {
    ($($constant:ident: $default:ty = $name:literal, $value:expr;)*) => {
        $(pub(crate) const $constant: Setting<$default> = Setting { name: $name, default: $value };)*

        #[cfg(test)]
        fn published() -> Vec<tests::Published> {
            vec![$((&$constant).into()),*]
        }
    };
}

settings! {
    ACCESS_INTERVAL_SECONDS: u32 = "GITHUB_COLLECTOR_ACCESS_INTERVAL_SECONDS", 21600;
    INTERVAL_SECONDS: u32 = "GITHUB_COLLECTOR_INTERVAL_SECONDS", 300;
    LEDGER_URL: Required = "GITHUB_COLLECTOR_LEDGER_URL", Required;
    LOG: &str = "GITHUB_COLLECTOR_LOG", "info";
    SCOPES: Required = "GITHUB_COLLECTOR_SCOPES", Required;
    TOKEN: RequiredSecret = "GITHUB_COLLECTOR_TOKEN_<OWNER>", RequiredSecret;
}

impl Setting<RequiredSecret> {
    /// The name of the variable for one owner.
    pub(crate) fn name_for(&self, owner: &str) -> String {
        self.name
            .replace("<OWNER>", &owner.to_ascii_uppercase().replace('-', "_"))
    }
}

#[cfg(test)]
#[path = "../tests/settings/mod.rs"]
mod tests;
