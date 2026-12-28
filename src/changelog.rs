use std::fmt::Write as _;

use semver::Version;

use crate::commit::Change;

pub const MARKER: &str = "<!-- bureaucrate goes here -->";
const RELEASE_KIND: &str = "release";

pub struct Dependency {
    pub name: String,
    pub version: String,
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn indent(text: &str) -> String {
    text.lines()
        .map(|l| {
            if l.is_empty() {
                String::new()
            } else {
                format!("  {l}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

struct Renderer {
    show_scope: bool,
}

impl Renderer {
    fn line(&self, c: &Change) -> String {
        let summary = if c.summary.is_empty() {
            "(no description)".to_owned()
        } else {
            capitalize(&c.summary)
        };
        let scope = match (&c.scope, self.show_scope) {
            (Some(scope), true) => format!("{scope}: "),
            _ => String::new(),
        };
        format!("{scope}{summary}")
    }

    fn item(&self, c: &Change, prefix: &str) -> String {
        let mut out = format!("- {prefix}{}", self.line(c));
        if let Some(body) = &c.body {
            write!(out, "\n\n{}", indent(body)).expect("string write");
        }
        out
    }
}

fn section(out: &mut Vec<String>, title: &str, items: Vec<String>) {
    if !items.is_empty() {
        out.push(format!("### {title}\n\n{}\n", items.join("\n")));
    }
}

pub fn render(changes: &[&Change], deps: &[Dependency], show_scope: bool) -> String {
    let r = Renderer { show_scope };
    let mut sections = vec![];

    section(
        &mut sections,
        "Product changes",
        changes
            .iter()
            .filter_map(|c| c.product.as_ref())
            .map(|p| format!("- {}", indent(p).trim_start()))
            .collect(),
    );
    section(
        &mut sections,
        "Breaking changes",
        changes
            .iter()
            .filter(|c| c.is_breaking())
            .map(|c| match &c.breaking {
                Some(text) => format!("- {}", indent(text).trim_start()),
                None => format!("- {}", r.line(c)),
            })
            .collect(),
    );

    let feats: Vec<&&Change> = changes.iter().filter(|c| c.is("feat")).collect();
    let described: Vec<String> = feats
        .iter()
        .filter_map(|c| {
            c.body
                .as_ref()
                .map(|body| format!("#### {}\n\n{body}\n", r.line(c)))
        })
        .collect();
    let has_described = !described.is_empty();
    if has_described {
        sections.push(format!("### Added features\n\n{}", described.join("\n")));
    }
    section(
        &mut sections,
        if has_described {
            "Other features"
        } else {
            "Added features"
        },
        feats
            .iter()
            .filter(|c| c.body.is_none())
            .map(|c| format!("- {}", r.line(c)))
            .collect(),
    );
    section(
        &mut sections,
        "Bugfixes",
        changes
            .iter()
            .filter(|c| c.is("fix"))
            .map(|c| r.item(c, ""))
            .collect(),
    );
    section(
        &mut sections,
        "Other changes",
        changes
            .iter()
            .filter(|c| !c.is("feat") && !c.is("fix") && !c.is(RELEASE_KIND))
            .map(|c| match &c.kind {
                Some(kind) => r.item(c, &format!("{kind}: ")),
                None => r.item(c, ""),
            })
            .collect(),
    );
    section(
        &mut sections,
        "Dependencies",
        deps.iter()
            .map(|d| format!("- Updated `{}` to {}", d.name, d.version))
            .collect(),
    );
    sections.join("\n")
}

pub fn entry(version: &Version, date: &str, body: &str) -> String {
    if body.is_empty() {
        format!("## [v{version}] {date}\n")
    } else {
        format!("## [v{version}] {date}\n\n{body}")
    }
}

fn entry_header(version: &Version) -> String {
    format!("## [v{version}] ")
}

pub fn insert(old: &str, entry: &str) -> String {
    let out = match old.find(MARKER) {
        Some(pos) => {
            let (head, tail) = old.split_at(pos + MARKER.len());
            format!("{head}\n\n{entry}\n{}", tail.trim_start_matches('\n'))
        }
        None if old.trim().is_empty() => format!("# Changelog\n\n{MARKER}\n\n{entry}"),
        None => match old.split_once('\n') {
            Some((title, rest)) if title.starts_with("# ") => format!(
                "{title}\n\n{MARKER}\n\n{entry}\n{}",
                rest.trim_start_matches('\n')
            ),
            _ => format!("{MARKER}\n\n{entry}\n{old}"),
        },
    };
    format!("{}\n", out.trim_end())
}

pub fn remove(old: &str, version: &Version) -> String {
    let Some(pos) = old.find(MARKER) else {
        return old.to_owned();
    };
    let after = pos + MARKER.len();
    let rest = &old[after..];
    let start = after + (rest.len() - rest.trim_start_matches('\n').len());
    if !old[start..].starts_with(&entry_header(version)) {
        return old.to_owned();
    }
    let end = old[start + 1..]
        .find("\n## [v")
        .map_or(old.len(), |i| start + 1 + i + 1);
    format!("{}{}", &old[..start], &old[end..])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    #[test]
    fn renders_sections() {
        let changes = [
            Change::parse("feat(chrome): theme picker\n"),
            Change::parse("feat: described\n\nLong\ntext\n"),
            Change::parse("fix: crash\n\ndetails\n"),
            Change::parse("refactor!: rename\n\nBREAKING CHANGE: api gone\n"),
            Change::parse("fixup stickers"),
            Change::parse("release: seal 2"),
        ];
        let refs: Vec<&Change> = changes.iter().collect();
        let deps = [Dependency {
            name: "@x/dep".into(),
            version: "0.2.1".into(),
        }];
        let out = render(&refs, &deps, true);
        assert_eq!(
            out,
            "### Breaking changes\n\n- api gone\n\n\
             ### Added features\n\n#### Described\n\nLong\ntext\n\n\
             ### Other features\n\n- chrome: Theme picker\n\n\
             ### Bugfixes\n\n- Crash\n\n  details\n\n\
             ### Other changes\n\n- refactor: Rename\n- Fixup stickers\n\n\
             ### Dependencies\n\n- Updated `@x/dep` to 0.2.1\n"
        );
    }

    #[test]
    fn insert_and_remove() {
        let first = insert(
            "",
            &entry(&v("0.1.0"), "2026-01-01", "### Bugfixes\n\n- A `a`\n"),
        );
        assert_eq!(
            first,
            "# Changelog\n\n<!-- bureaucrate goes here -->\n\n## [v0.1.0] 2026-01-01\n\n### Bugfixes\n\n- A `a`\n"
        );
        let second = insert(
            &first,
            &entry(&v("0.1.1"), "2026-01-02", "### Bugfixes\n\n- B `b`\n"),
        );
        assert_eq!(
            second,
            "# Changelog\n\n<!-- bureaucrate goes here -->\n\n## [v0.1.1] 2026-01-02\n\n### Bugfixes\n\n- B `b`\n\n## [v0.1.0] 2026-01-01\n\n### Bugfixes\n\n- A `a`\n"
        );
        assert_eq!(remove(&second, &v("0.1.1")), first);
        assert_eq!(remove(&second, &v("0.1.0")), second);
        let only = remove(&first, &v("0.1.0"));
        assert_eq!(only, "# Changelog\n\n<!-- bureaucrate goes here -->\n\n");
        assert_eq!(
            insert(
                &only,
                &entry(&v("0.1.0"), "2026-01-01", "### Bugfixes\n\n- A `a`\n")
            ),
            first
        );
    }

    #[test]
    fn insert_into_foreign_changelog() {
        let out = insert("# Changelog\n\n## 0.0.1\n\nold\n", "## [v0.0.2] d\n");
        assert_eq!(
            out,
            "# Changelog\n\n<!-- bureaucrate goes here -->\n\n## [v0.0.2] d\n\n## 0.0.1\n\nold\n"
        );
    }
}
