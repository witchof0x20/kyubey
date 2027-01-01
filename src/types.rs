//! Validated strings. None of these can be mistaken for a command-line option
//! or contain shell metacharacters.
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

macro_rules! checked_string {
    ($(#[$m:meta])* $name:ident, $check:expr) => {
        $(#[$m])*
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);
        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }
        impl TryFrom<String> for $name {
            type Error = anyhow::Error;
            fn try_from(s: String) -> Result<Self> {
                let check: fn(&str) -> bool = $check;
                if !check(&s) {
                    bail!(concat!("invalid ", stringify!($name), ": {:?}"), s);
                }
                Ok(Self(s))
            }
        }
        impl From<$name> for String {
            fn from(v: $name) -> String {
                v.0
            }
        }
        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.pad(&self.0)
            }
        }
    };
}

fn word(s: &str, extra: &[u8]) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
}

checked_string!(
    /// The name a machine goes by in kyubey and in `nixosConfigurations`.
    HostName,
    |s| word(s, b"._-")
);
checked_string!(
    /// An ssh destination: an alias from ssh_config, or `user@host`.
    SshDest,
    |s| word(s, b"._-@")
);
checked_string!(
    /// An address one host can dial another on.
    Address,
    |s| word(s, b"._-:")
);
checked_string!(
    /// A login name.
    UserName,
    |s| word(s, b"._-")
);
checked_string!(
    /// A binary cache Nix can be asked about over HTTP, without a trailing slash.
    CacheUrl,
    |s| {
        let rest = s
            .strip_prefix("https://")
            .or_else(|| s.strip_prefix("http://"));
        rest.is_some_and(|r| word(r, b"._-:/?=&%~") && !r.ends_with('/'))
    }
);
checked_string!(
    /// A top-level path in /nix/store.
    StorePath,
    |s| {
        let Some((hash, name)) = s
            .strip_prefix("/nix/store/")
            .and_then(|r| r.split_once('-'))
        else {
            return false;
        };
        hash.len() == 32
            && hash
                .bytes()
                .all(|b| b"0123456789abcdfghijklmnpqrsvwxyz".contains(&b))
            && !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+-._?=".contains(&b))
    }
);

impl StorePath {
    pub fn is_drv(&self) -> bool {
        self.0.ends_with(".drv")
    }
    pub fn hash(&self) -> &str {
        &self.0["/nix/store/".len()..][..32]
    }
    /// The part after the hash.
    pub fn name(&self) -> &str {
        &self.0["/nix/store/".len() + 33..]
    }
}
