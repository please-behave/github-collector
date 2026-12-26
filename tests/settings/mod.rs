//! @verifies REQ-0013

use std::{fs, path::Path};

use serde::{Deserialize, Serialize};

use super::{Required, RequiredSecret, Setting, published};

#[derive(Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Published {
    name: String,
    required: bool,
    default: Option<String>,
    secret: bool,
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Document {
    format: u32,
    settings: Vec<Published>,
}

impl Published {
    fn required(name: &str, secret: bool) -> Self {
        Self {
            name: name.to_owned(),
            required: true,
            default: None,
            secret,
        }
    }

    fn optional(name: &str, default: String) -> Self {
        Self {
            name: name.to_owned(),
            required: false,
            default: Some(default),
            secret: false,
        }
    }
}

impl From<&Setting<Required>> for Published {
    fn from(setting: &Setting<Required>) -> Self {
        Self::required(setting.name, false)
    }
}

impl From<&Setting<RequiredSecret>> for Published {
    fn from(setting: &Setting<RequiredSecret>) -> Self {
        Self::required(setting.name, true)
    }
}

impl From<&Setting<&str>> for Published {
    fn from(setting: &Setting<&str>) -> Self {
        Self::optional(setting.name, setting.default.to_owned())
    }
}

impl From<&Setting<u32>> for Published {
    fn from(setting: &Setting<u32>) -> Self {
        Self::optional(setting.name, setting.default.to_string())
    }
}

#[test]
fn the_published_list_matches_the_settings_in_the_code() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("why/contracts/settings.json");
    let document: Document = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    let mut settings = published();
    settings.sort_by(|left, right| left.name.cmp(&right.name));
    let expected = Document {
        format: 1,
        settings,
    };
    assert_eq!(
        document,
        expected,
        "why/contracts/settings.json must read:\n{}",
        serde_json::to_string_pretty(&expected).unwrap()
    );
}

#[test]
fn only_the_settings_module_names_variables() {
    let sources = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for entry in fs::read_dir(sources).unwrap() {
        let path = entry.unwrap().path();
        assert!(
            path.is_file(),
            "{} is not covered by this test",
            path.display()
        );
        if path.file_name().unwrap() != "settings.rs" {
            let source = fs::read_to_string(&path).unwrap();
            assert!(
                !source.contains("\"GITHUB_COLLECTOR_"),
                "{} names a variable, declare it in src/settings.rs",
                path.display()
            );
        }
    }
}
