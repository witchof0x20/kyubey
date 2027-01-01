//! Recognizer for `.drv` files (the ATerm `Derive(...)` form).
use crate::types::StorePath;
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;

#[derive(Debug)]
pub struct Output {
    pub path: StorePath,
    /// Fixed-output: the hash is known, so this is a download.
    pub fixed: bool,
}

#[derive(Debug)]
pub struct Drv {
    pub outputs: BTreeMap<String, Output>,
    pub input_drvs: BTreeMap<StorePath, Vec<String>>,
    pub input_srcs: Vec<StorePath>,
    pub system: String,
    env: BTreeMap<String, String>,
    structured: Option<serde_json::Map<String, serde_json::Value>>,
}

impl Drv {
    pub fn parse(text: &str) -> Result<Self> {
        let mut p = Parser { rest: text };
        p.lit("Derive(")?;
        let mut outputs = BTreeMap::new();
        for (name, path, _algo, hash) in p.list(|p| {
            p.lit("(")?;
            let name = p.string()?;
            p.lit(",")?;
            let path = p.string()?;
            p.lit(",")?;
            let algo = p.string()?;
            p.lit(",")?;
            let hash = p.string()?;
            p.lit(")")?;
            Ok((name, path, algo, hash))
        })? {
            let path = StorePath::try_from(path).context(
                "output without a fixed path (content-addressed derivations are unsupported)",
            )?;
            outputs.insert(
                name,
                Output {
                    path,
                    fixed: !hash.is_empty(),
                },
            );
        }
        p.lit(",")?;
        let input_drvs = p
            .list(|p| {
                p.lit("(")?;
                let path = StorePath::try_from(p.string()?)?;
                p.lit(",")?;
                let outs = p.list(Parser::string)?;
                p.lit(")")?;
                Ok((path, outs))
            })?
            .into_iter()
            .collect();
        p.lit(",")?;
        let input_srcs = p
            .list(Parser::string)?
            .into_iter()
            .map(StorePath::try_from)
            .collect::<Result<_>>()?;
        p.lit(",")?;
        let system = p.string()?;
        p.lit(",")?;
        p.string()?; // builder
        p.lit(",")?;
        p.list(Parser::string)?; // args
        p.lit(",")?;
        let env: BTreeMap<_, _> = p
            .list(|p| {
                p.lit("(")?;
                let k = p.string()?;
                p.lit(",")?;
                let v = p.string()?;
                p.lit(")")?;
                Ok((k, v))
            })?
            .into_iter()
            .collect();
        p.lit(")")?;
        if !p.rest.is_empty() {
            bail!("trailing data after derivation");
        }
        let structured = env
            .get("__json")
            .map(|j| serde_json::from_str(j))
            .transpose()
            .context("invalid structured attributes")?;
        Ok(Self {
            outputs,
            input_drvs,
            input_srcs,
            system,
            env,
            structured,
        })
    }

    /// `requiredSystemFeatures`, sorted.
    pub fn features(&self) -> Vec<&str> {
        let mut v: Vec<&str> = match &self.structured {
            Some(s) => s
                .get("requiredSystemFeatures")
                .and_then(|f| f.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
                .unwrap_or_default(),
            None => self
                .env
                .get("requiredSystemFeatures")
                .map(|f| f.split_ascii_whitespace().collect())
                .unwrap_or_default(),
        };
        v.sort_unstable();
        v
    }

    fn attr(&self, k: &str) -> Option<String> {
        match &self.structured {
            Some(s) => s.get(k).map(|v| match v {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Bool(false) | serde_json::Value::Null => String::new(),
                v => v.to_string(),
            }),
            None => self.env.get(k).cloned(),
        }
    }

    fn is_set(&self, k: &str) -> bool {
        self.attr(k).is_some_and(|v| !v.is_empty())
    }

    /// No source to compile: config files, symlink trees, wrappers.
    pub fn is_trivial(&self) -> bool {
        !(self.is_set("src") || self.is_set("srcs"))
    }

    /// Has a source, but probably only unpacks or patches it.
    pub fn is_repackaging(&self) -> bool {
        let no_compiler = self.attr("stdenv").is_some_and(|s| s.ends_with("-no-cc"))
            && !self
                .input_drvs
                .keys()
                .any(|d| d.name().starts_with("dotnet-sdk"));
        self.is_set("dontBuild") || self.is_set("preferLocalBuild") || no_compiler
    }

    /// Nix builds these itself even if a cache has them.
    pub fn refuses_cache(&self) -> bool {
        self.attr("allowSubstitutes").is_some_and(|v| v.is_empty())
    }

    pub fn is_fixed_output(&self) -> bool {
        self.outputs.values().any(|o| o.fixed)
    }
}

struct Parser<'a> {
    rest: &'a str,
}

impl Parser<'_> {
    fn lit(&mut self, s: &str) -> Result<()> {
        match self.rest.strip_prefix(s) {
            Some(r) => {
                self.rest = r;
                Ok(())
            }
            None => bail!("expected {s:?}, {} bytes before the end", self.rest.len()),
        }
    }

    fn string(&mut self) -> Result<String> {
        self.lit("\"")?;
        let mut out = String::new();
        let mut chars = self.rest.char_indices();
        while let Some((i, c)) = chars.next() {
            match c {
                '"' => {
                    self.rest = &self.rest[i + 1..];
                    return Ok(out);
                }
                '\\' => out.push(match chars.next() {
                    Some((_, 'n')) => '\n',
                    Some((_, 'r')) => '\r',
                    Some((_, 't')) => '\t',
                    Some((_, c @ ('"' | '\\'))) => c,
                    _ => bail!("invalid escape in string"),
                }),
                c => out.push(c),
            }
        }
        bail!("unterminated string")
    }

    fn list<T>(&mut self, mut item: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        self.lit("[")?;
        let mut out = Vec::new();
        if self.rest.starts_with(']') {
            self.lit("]")?;
            return Ok(out);
        }
        loop {
            out.push(item(self)?);
            if self.rest.starts_with(',') {
                self.lit(",")?;
            } else {
                self.lit("]")?;
                return Ok(out);
            }
        }
    }
}
