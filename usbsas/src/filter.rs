//! File name filters, from the `filters` section of the configuration.
//! Matching files are excluded from transfers.

#[cfg(test)]
use serde::{Deserialize, Serialize};
use usbsas_config::Filter;

/// A filter rule. A file name matches if it satisfies every condition that is
/// set (case insensitive).
#[cfg_attr(test, derive(Serialize, Deserialize))]
pub struct Rule {
    /// Name contains all these strings
    pub contain: Option<Vec<String>>,
    /// Name starts with this string
    pub start: Option<String>,
    /// Name ends with this string
    pub end: Option<String>,
    /// Name is exactly this string
    pub exact: Option<String>,
}

impl From<Filter> for Rule {
    fn from(filter: Filter) -> Self {
        Self {
            contain: filter.contain,
            start: filter.start,
            end: filter.end,
            exact: filter.exact,
        }
    }
}

impl Rule {
    fn into_lowercase(self) -> Self {
        Rule {
            contain: self
                .contain
                .map(|v| v.iter().map(|s| s.to_lowercase()).collect()),
            start: self.start.map(|v| v.to_lowercase()),
            end: self.end.map(|v| v.to_lowercase()),
            exact: self.exact.map(|v| v.to_lowercase()),
        }
    }

    /// Whether `input` matches this rule, the rule must be lowercase.
    fn match_(&self, input: &str) -> bool {
        let input = input.to_lowercase();
        if let Some(ref exact) = self.exact
            && input != *exact
        {
            return false;
        }
        if let Some(ref contain) = self.contain {
            for pattern in contain.iter() {
                if !input.contains(pattern) {
                    return false;
                }
            }
        }
        if let Some(ref start) = self.start
            && !input.starts_with(start)
        {
            return false;
        }
        if let Some(ref end) = self.end
            && !input.ends_with(end)
        {
            return false;
        }
        true
    }
}

/// A set of filter rules.
#[cfg_attr(test, derive(Serialize, Deserialize))]
pub struct Rules {
    pub rules: Vec<Rule>,
}

impl From<Vec<Filter>> for Rules {
    fn from(pf: Vec<Filter>) -> Self {
        Self {
            rules: pf.into_iter().map(Rule::from).collect(),
        }
    }
}

impl Rules {
    /// Lowercase all rules, required before matching.
    pub fn into_lowercase(self) -> Self {
        Rules {
            rules: self.rules.into_iter().map(|f| f.into_lowercase()).collect(),
        }
    }

    /// Return true if a file name matches a rule
    pub fn match_all(&self, input: &str) -> bool {
        self.rules.iter().any(|f| f.match_(input))
    }

    /// Return true if the base name of `path`, or of one of its parent
    /// directories, matches a rule: the content of a filtered directory is
    /// filtered too.
    pub fn match_path(&self, path: &str) -> bool {
        path.split('/')
            .filter(|name| !name.is_empty())
            .any(|name| self.match_all(name))
    }
}

#[cfg(test)]
mod tests {
    use crate::filter::Rules;
    use toml;

    const CONF: &str = r#"
[[rules]]
contain = ["__MACOSX"]

[[rules]]
contain = ["frag1", "frag2"]
start = "X"
end = "Y"

[[rules]]
start = ".bad"

[[rules]]
start = ".DS"
end = "_Store"

[[rules]]
end = ".lnk"

[[rules]]
exact = "lorem"

[[rules]]
exact = "lorem ipsum"

"#;

    /// The filters of the configuration shipped with usbsas, applied like the
    /// server does: to the base name of the file and of its parents.
    #[test]
    fn default_config_filters() {
        let config = usbsas_config::conf_parse(include_str!("../assets/config.toml")).unwrap();
        let rules = Rules::from(config.filters.unwrap()).into_lowercase();
        for path in [
            "/__MACOSX",
            "/dir/__MACOSX/file",
            "/.DS_Store",
            "/dir/.ds_store",
            "/Thumbs.db",
            "/dir/thumbs.db",
            "/shortcut.lnk",
            "/dir/shortcut.LNK",
            "/autorun.inf",
            "/AUTORUN.INF",
            // exact applies to the base name, in any directory
            "/dir/autorun.inf",
            // children of a filtered directory are filtered
            "/autorun.inf/file",
            "/dir/__macosx/sub/dir/file.txt",
            "/dir.lnk/whatever",
        ] {
            assert!(rules.match_path(path), "{path}");
        }
        for path in [
            "/",
            "/file.txt",
            "/dir/file.txt",
            "/macosx",
            // end must match the end of the name
            "/dir/shortcut.LNK.whatever",
            "/dir/a.lnk.d/file",
            // exact must match the whole name
            "/autorun.inf.txt",
            // matched on each name, not across the path
            "/lnk/x",
            "/__mac/osx",
        ] {
            assert!(!rules.match_path(path), "{path}");
        }
    }

    /// `start` and `end` apply to each name, not to the whole path.
    #[test]
    fn test_filters_basename() {
        let rules: Rules = toml::from_str(CONF).expect("can't parse toml");
        let rules = rules.into_lowercase();
        assert!(rules.match_path("/dir/.bad"));
        assert!(rules.match_path("/.bad/file"));
        assert!(rules.match_path("/a/b/c.lnk"));
        assert!(rules.match_path("/a/c.lnk/d/e.txt"));
        assert!(rules.match_path("/a/lorem/b"));
        assert!(!rules.match_path("/a/b/lorem.txt"));
        assert!(rules.match_path("/lorem ipsum/x.txt"));
        assert!(!rules.match_path("/ipsum/x.lnk.d"));
        assert!(!rules.match_path("/X frag1/frag2 Y"));
        assert!(rules.match_path("/a/X frag1 frag2 Y/b"));
    }

    #[test]
    fn test_filters_from_config() {
        let rules: Rules = toml::from_str(CONF).expect("can't parse toml");
        let rules = rules.into_lowercase();
        assert!(!rules.match_all("good"));
        assert!(rules.match_all("bad.lnk"));
        assert!(!rules.match_all("good.lnk.not_ending"));
        assert!(rules.match_all("X frag1 frag2 Y"));
        assert!(!rules.match_all("X frag3 frag4 Y"));
        assert!(rules.match_all(".bad"));
        assert!(!rules.match_all("not_starting.bad"));
        assert!(rules.match_all(".__MACOSX"));
        assert!(rules.match_all(".DS_Store"));
        assert!(rules.match_all("lorem"));
        assert!(!rules.match_all("ipsum"));
    }
}
