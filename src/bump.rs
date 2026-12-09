use std::fmt;

use semver::{BuildMetadata, Prerelease, Version};

#[derive(PartialEq, Eq, PartialOrd, Ord, Debug, Default, Clone, Copy)]
pub enum Bump {
    #[default]
    None,
    PatchIndividual,
    Patch,
    Minor,
    Major,
}

impl fmt::Display for Bump {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::None => "none",
            Self::PatchIndividual => "patch-individual",
            Self::Patch => "patch",
            Self::Minor => "minor",
            Self::Major => "major",
        })
    }
}

impl Bump {
    pub const ALL: [Self; 5] = [
        Self::None,
        Self::PatchIndividual,
        Self::Patch,
        Self::Minor,
        Self::Major,
    ];
    pub const BASIC: [Self; 4] = [Self::None, Self::Patch, Self::Minor, Self::Major];

    pub fn propagates(self) -> bool {
        self >= Self::Patch
    }

    pub fn apply(&self, ver: &Version) -> Version {
        if self == &Self::None {
            return ver.clone();
        }
        if !ver.pre.is_empty() {
            return bump_prerelease(ver);
        }
        if ver.major == 0 {
            match self {
                Self::Major => Version {
                    major: 0,
                    minor: ver.minor + 1,
                    patch: 0,
                    pre: Prerelease::EMPTY,
                    build: BuildMetadata::EMPTY,
                },
                Self::Minor | Self::Patch | Self::PatchIndividual => Version {
                    major: 0,
                    minor: ver.minor,
                    patch: ver.patch + 1,
                    pre: Prerelease::EMPTY,
                    build: BuildMetadata::EMPTY,
                },
                Self::None => unreachable!(),
            }
        } else {
            match self {
                Self::Major => Version {
                    major: ver.major + 1,
                    minor: 0,
                    patch: 0,
                    pre: Prerelease::EMPTY,
                    build: BuildMetadata::EMPTY,
                },
                Self::Minor => Version {
                    major: ver.major,
                    minor: ver.minor + 1,
                    patch: 0,
                    pre: Prerelease::EMPTY,
                    build: BuildMetadata::EMPTY,
                },
                Self::Patch | Self::PatchIndividual => Version {
                    major: ver.major,
                    minor: ver.minor,
                    patch: ver.patch + 1,
                    pre: Prerelease::EMPTY,
                    build: BuildMetadata::EMPTY,
                },
                Self::None => unreachable!(),
            }
        }
    }
}

fn bump_prerelease(ver: &Version) -> Version {
    let pre = ver.pre.as_str();
    let head = pre.trim_end_matches(|c: char| c.is_ascii_digit());
    let digits = &pre[head.len()..];
    let next = if digits.is_empty() {
        format!("{pre}.1")
    } else {
        let n: u128 = digits.parse().expect("ascii digits");
        format!("{head}{}", n + 1)
    };
    Version {
        pre: Prerelease::new(&next).expect("incremented prerelease stays valid"),
        build: BuildMetadata::EMPTY,
        ..ver.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    #[test]
    fn zero_major() {
        assert_eq!(Bump::Major.apply(&v("0.3.2")), v("0.4.0"));
        assert_eq!(Bump::Minor.apply(&v("0.3.2")), v("0.3.3"));
        assert_eq!(Bump::Patch.apply(&v("0.3.2")), v("0.3.3"));
        assert_eq!(Bump::PatchIndividual.apply(&v("0.3.2")), v("0.3.3"));
        assert_eq!(Bump::None.apply(&v("0.3.2")), v("0.3.2"));
    }

    #[test]
    fn stable() {
        assert_eq!(Bump::Major.apply(&v("1.2.3")), v("2.0.0"));
        assert_eq!(Bump::Minor.apply(&v("1.2.3")), v("1.3.0"));
        assert_eq!(Bump::Patch.apply(&v("1.2.3")), v("1.2.4"));
        assert_eq!(Bump::PatchIndividual.apply(&v("1.2.3")), v("1.2.4"));
    }

    #[test]
    fn prerelease() {
        assert_eq!(Bump::Major.apply(&v("0.5.0-pre99")), v("0.5.0-pre100"));
        assert_eq!(Bump::Patch.apply(&v("1.0.0-rc.1")), v("1.0.0-rc.2"));
        assert_eq!(Bump::Patch.apply(&v("1.0.0-alpha")), v("1.0.0-alpha.1"));
        assert_eq!(Bump::None.apply(&v("0.5.0-pre99")), v("0.5.0-pre99"));
    }
}
