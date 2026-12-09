use crate::bump::Bump;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub kind: Option<String>,
    pub scope: Option<String>,
    pub bang: bool,
    pub summary: String,
    pub body: Option<String>,
    pub breaking: Option<String>,
    pub product: Option<String>,
}

const MERGE_PREFIXES: &[&str] = &[
    "Merge branch ",
    "Merge pull request ",
    "Merge remote-tracking branch ",
    "fixup!",
];
const ALIASES: &[(&str, &str)] = &[
    ("doc:", "docs:"),
    ("doc(", "docs("),
    ("feature:", "feat:"),
    ("Fix:", "fix:"),
];
const BREAKING: &[&str] = &["BREAKING CHANGE: ", "BREAKING-CHANGE: "];
const PRODUCT: &[&str] = &["PRODUCT: "];
const INDIVIDUAL: &[&str] = &["docs", "test", "ci", "chore", "style", "refactor", "build"];

impl Change {
    pub fn parse(message: &str) -> Self {
        let lines = trim_empty(message.lines().map(str::trim_end).collect());
        let header = lines.first().copied().unwrap_or("");
        let body = strip_trailers(trim_empty(lines.get(1..).unwrap_or(&[]).to_vec()));
        let (rest, breaking) = split_category(&body, BREAKING);
        let (rest, product) = split_category(&rest, PRODUCT);
        let rest = trim_empty(rest);
        let body = (!rest.is_empty()).then(|| rest.join("\n"));

        let header = normalize(header);
        let (kind, scope, bang, summary) =
            parse_header(&header).unwrap_or_else(|| (None, None, false, header.trim().to_owned()));
        Self {
            kind,
            scope,
            bang,
            summary,
            body,
            breaking,
            product,
        }
    }

    pub fn is(&self, kind: &str) -> bool {
        self.kind.as_deref() == Some(kind)
    }

    pub fn is_breaking(&self) -> bool {
        self.bang || self.breaking.is_some()
    }

    pub fn bump(&self) -> Bump {
        if self.is_breaking() {
            Bump::Major
        } else if self.is("feat") {
            Bump::Minor
        } else if INDIVIDUAL.iter().any(|k| self.is(k)) {
            Bump::PatchIndividual
        } else {
            Bump::Patch
        }
    }
}

fn trim_empty(lines: Vec<&str>) -> Vec<&str> {
    let start = lines
        .iter()
        .position(|l| !l.trim().is_empty())
        .unwrap_or(lines.len());
    let end = lines
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .map_or(start, |i| i + 1);
    lines[start..end].to_vec()
}

fn is_trailer(line: &str) -> bool {
    let Some((key, _)) = line.split_once(':') else {
        return false;
    };
    let key = key.trim_end();
    !key.is_empty()
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && !BREAKING.iter().any(|p| line.starts_with(p))
        && !PRODUCT.iter().any(|p| line.starts_with(p))
}

fn strip_trailers(body: Vec<&str>) -> Vec<&str> {
    let start = body
        .iter()
        .rposition(|l| l.trim().is_empty())
        .map_or(0, |i| i + 1);
    if start < body.len() && body[start..].iter().all(|l| is_trailer(l)) {
        trim_empty(body[..start].to_vec())
    } else {
        body
    }
}

fn split_category<'a>(lines: &[&'a str], prefixes: &[&str]) -> (Vec<&'a str>, Option<String>) {
    for (i, line) in lines.iter().enumerate() {
        if let Some(prefix) = prefixes.iter().find(|p| line.starts_with(**p)) {
            let text = lines[i..].join("\n");
            return (
                lines[..i].to_vec(),
                Some(text[prefix.len()..].trim().to_owned()),
            );
        }
    }
    (lines.to_vec(), None)
}

fn normalize(header: &str) -> String {
    ALIASES.iter().fold(header.to_owned(), |h, (from, to)| {
        match h.strip_prefix(from) {
            Some(rest) => format!("{to}{rest}"),
            None => h,
        }
    })
}

type Header = (Option<String>, Option<String>, bool, String);

fn parse_header(header: &str) -> Option<Header> {
    if MERGE_PREFIXES.iter().any(|p| header.starts_with(p)) {
        return Some((Some("chore".to_owned()), None, false, header.to_owned()));
    }
    let kind_len = header
        .find(|c: char| !c.is_ascii_lowercase())
        .unwrap_or(header.len());
    if kind_len == 0 {
        return None;
    }
    let (kind, mut rest) = header.split_at(kind_len);
    let mut scope = None;
    if let Some(inner) = rest.strip_prefix('(') {
        let close = inner.find(')')?;
        let s = inner[..close].trim();
        if s.is_empty() {
            return None;
        }
        scope = Some(s.to_owned());
        rest = &inner[close + 1..];
    }
    let bang = rest.starts_with('!');
    if bang {
        rest = &rest[1..];
    }
    let summary = rest.strip_prefix(": ")?.trim();
    if summary.is_empty() {
        return None;
    }
    Some((Some(kind.to_owned()), scope, bang, summary.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conventional() {
        let c = Change::parse("feat(chrome): better cmd/copy\n");
        assert_eq!(c.kind.as_deref(), Some("feat"));
        assert_eq!(c.scope.as_deref(), Some("chrome"));
        assert_eq!(c.summary, "better cmd/copy");
        assert_eq!(c.body, None);
        assert_eq!(c.bump(), Bump::Minor);
    }

    #[test]
    fn body_and_trailers() {
        let c = Change::parse(
            "fix: thing\n\nLong text\nmore\n\nSigned-off-by: A <a@b>\nCo-Authored-By: B <b@c>\n",
        );
        assert_eq!(c.body.as_deref(), Some("Long text\nmore"));
        assert_eq!(c.bump(), Bump::Patch);
    }

    #[test]
    fn breaking_and_product() {
        let c = Change::parse(
            "refactor!: rename\n\nwhy\n\nPRODUCT: new thing\n\nBREAKING CHANGE: old api gone\nreally\n",
        );
        assert!(c.bang);
        assert_eq!(c.breaking.as_deref(), Some("old api gone\nreally"));
        assert_eq!(c.product.as_deref(), Some("new thing"));
        assert_eq!(c.body.as_deref(), Some("why"));
        assert_eq!(c.bump(), Bump::Major);
    }

    #[test]
    fn individual_kinds() {
        for msg in [
            "docs: x",
            "refactor(core): x",
            "build: x",
            "Merge branch 'x'",
        ] {
            assert_eq!(Change::parse(msg).bump(), Bump::PatchIndividual, "{msg:?}");
        }
        assert_eq!(Change::parse("fix: x").bump(), Bump::Patch);
        assert_eq!(Change::parse("perf: x").bump(), Bump::Patch);
        assert_eq!(Change::parse("chore!: x").bump(), Bump::Major);
    }

    #[test]
    fn product_as_last_paragraph_is_not_a_trailer() {
        let c = Change::parse("feat: x\n\nPRODUCT: shiny\n");
        assert_eq!(c.product.as_deref(), Some("shiny"));
    }

    #[test]
    fn aliases_and_merges() {
        assert_eq!(Change::parse("doc(x): y").kind.as_deref(), Some("docs"));
        assert_eq!(Change::parse("Fix: y").kind.as_deref(), Some("fix"));
        assert_eq!(Change::parse("feature: y").kind.as_deref(), Some("feat"));
        let m = Change::parse("Merge branch 'x' into main");
        assert_eq!(m.kind.as_deref(), Some("chore"));
        assert_eq!(m.summary, "Merge branch 'x' into main");
    }

    #[test]
    fn unconventional() {
        for msg in [
            "",
            "fixup stickers",
            "flake.lock: Update (#230)",
            "feat:",
            "Feat: x",
        ] {
            let c = Change::parse(msg);
            assert_eq!(c.kind, None, "{msg:?}");
            assert_eq!(c.summary, msg.trim());
            assert_eq!(c.bump(), Bump::Patch);
        }
    }
}
