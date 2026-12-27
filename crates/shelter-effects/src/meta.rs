//! The effects of an evaluated flake, as the guest's `hercules.nix` describes them.

use serde::Deserialize;

pub const MIN_TIMEOUT_SECS: i32 = 60;
pub const MAX_TIMEOUT_SECS: i32 = 3600;

/// What starts an effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    Push,
    Schedule,
}

/// The JSON in the `fingerprint` of an output of kind `effects`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct EffectMeta {
    pub trigger: Trigger,
    #[serde(default)]
    pub no_supersede: bool,
    /// Only for [`Trigger::Schedule`].
    #[serde(default)]
    pub when: Option<serde_json::Value>,
    /// The derivation's `effectTimeout`.
    #[serde(default)]
    pub timeout_secs: Option<i64>,
    /// The derivation's `shelterHosts`: the `nixosConfigurations` it deploys.
    #[serde(default)]
    pub hosts: Vec<String>,
}

impl EffectMeta {
    pub fn parse(fingerprint: Option<&str>) -> anyhow::Result<Self> {
        let json = fingerprint.ok_or_else(|| anyhow::anyhow!("the effect has no description"))?;
        Ok(serde_json::from_str(json)?)
    }

    /// The effect's own timeout within the allowed range, if it sets one.
    pub fn timeout(&self) -> Option<i32> {
        let secs = i32::try_from(self.timeout_secs?).unwrap_or(MAX_TIMEOUT_SECS);
        Some(secs.clamp(MIN_TIMEOUT_SECS, MAX_TIMEOUT_SECS))
    }
}

/// An effect of a manifest that this system can run.
#[derive(Clone, Debug)]
pub struct EvaluatedEffect {
    pub name: String,
    pub derivation: String,
    pub meta: EffectMeta,
}

#[derive(Deserialize)]
struct Manifest {
    #[serde(default)]
    outputs: Vec<Output>,
}

#[derive(Deserialize)]
struct Output {
    kind: String,
    system: Option<String>,
    name: String,
    derivation: Option<String>,
    fingerprint: Option<String>,
}

/// The effects for `system` in the manifest that `playpen-nix-eval` printed.
pub fn effects(manifest: &[u8], system: &str) -> anyhow::Result<Vec<EvaluatedEffect>> {
    let manifest: Manifest = serde_json::from_slice(manifest)?;
    manifest
        .outputs
        .into_iter()
        .filter(|output| output.kind == "effects" && output.system.as_deref() == Some(system))
        .filter_map(|output| {
            let derivation = output.derivation?;
            let meta = EffectMeta::parse(output.fingerprint.as_deref());
            Some(meta.map(|meta| EvaluatedEffect {
                name: output.name,
                derivation,
                meta,
            }))
        })
        .collect()
}
