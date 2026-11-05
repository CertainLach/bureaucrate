use std::fmt;

use anyhow::{Result, anyhow, bail};
use semver::Version;

pub const TRAILER: &str = "Bureaucrate-Seal";
pub const RELEASE_PREFIX: &str = "release: ";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Marker {
    Global(Version),
    Local(u64),
}

impl fmt::Display for Marker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Global(version) => write!(f, "global {version}"),
            Self::Local(serial) => write!(f, "local {serial}"),
        }
    }
}

impl Marker {
    pub fn header(&self) -> String {
        match self {
            Self::Global(version) => format!("{RELEASE_PREFIX}v{version}"),
            Self::Local(serial) => format!("{RELEASE_PREFIX}seal {serial}"),
        }
    }

    fn parse_value(value: &str) -> Result<Self> {
        let (mode, rest) = value
            .trim()
            .split_once(' ')
            .ok_or_else(|| anyhow!("malformed {TRAILER} trailer: {value:?}"))?;
        let rest = rest.trim();
        Ok(match mode {
            "global" => Self::Global(Version::parse(rest)?),
            "local" => Self::Local(rest.parse()?),
            _ => bail!("unknown {TRAILER} mode {mode:?}"),
        })
    }
}

pub fn parse(description: &str) -> Result<Option<Marker>> {
    let mut found = None;
    for trailer in jj_lib::trailer::parse_description_trailers(description) {
        if trailer.key == TRAILER {
            if found.is_some() {
                bail!("multiple {TRAILER} trailers in one description");
            }
            found = Some(Marker::parse_value(&trailer.value)?);
        }
    }
    Ok(found)
}

pub fn strip(description: &str) -> String {
    let prefix = format!("{TRAILER}:");
    let kept: Vec<&str> = description
        .lines()
        .filter(|line| !line.starts_with(&prefix))
        .collect();
    let text = kept.join("\n");
    let text = text.trim_end();
    let generated = text.lines().count() == 1 && text.starts_with(RELEASE_PREFIX);
    if generated {
        String::new()
    } else {
        text.to_owned()
    }
}

pub fn apply(description: &str, marker: &Marker) -> String {
    let body = strip(description);
    let line = format!("{TRAILER}: {marker}");
    if body.is_empty() {
        format!("{}\n\n{line}\n", marker.header())
    } else if jj_lib::trailer::parse_description_trailers(&body).is_empty() {
        format!("{body}\n\n{line}\n")
    } else {
        format!("{body}\n{line}\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let desc = apply("feat: thing\n", &Marker::Local(3));
        assert_eq!(desc, "feat: thing\n\nBureaucrate-Seal: local 3\n");
        assert_eq!(parse(&desc).unwrap(), Some(Marker::Local(3)));
    }

    #[test]
    fn empty_gets_header() {
        let marker = Marker::Global(Version::parse("0.5.0-pre100").unwrap());
        let desc = apply("", &marker);
        assert_eq!(
            desc,
            "release: v0.5.0-pre100\n\nBureaucrate-Seal: global 0.5.0-pre100\n"
        );
        assert_eq!(parse(&desc).unwrap(), Some(marker));
    }

    #[test]
    fn joins_existing_trailers() {
        let desc = apply(
            "fix: x\n\nbody\n\nSigned-off-by: A <a@b>\n",
            &Marker::Local(1),
        );
        assert_eq!(
            desc,
            "fix: x\n\nbody\n\nSigned-off-by: A <a@b>\nBureaucrate-Seal: local 1\n"
        );
        assert_eq!(parse(&desc).unwrap(), Some(Marker::Local(1)));
    }

    #[test]
    fn reseal_replaces() {
        let first = apply("", &Marker::Local(1));
        let second = apply(&first, &Marker::Local(2));
        assert_eq!(second, "release: seal 2\n\nBureaucrate-Seal: local 2\n");
        let user = apply("feat: a\n", &Marker::Local(1));
        assert_eq!(
            apply(&user, &Marker::Local(2)),
            "feat: a\n\nBureaucrate-Seal: local 2\n"
        );
    }

    #[test]
    fn not_a_trailer() {
        assert_eq!(parse("Bureaucrate-Seal: local 1\n").unwrap(), None);
    }
}
