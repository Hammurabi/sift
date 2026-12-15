//! Intent-conditioned reciprocal rank fusion. No query text leaves the process
//! to classify intent. The original Plan supplies all candidate constraints.
use super::Plan;
use anyhow::{anyhow, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs::File, io::Read, sync::OnceLock};

#[derive(Clone, Copy, Serialize, Debug)]
pub(super) struct Blend {
    intent: &'static str,
    pub(super) lexical_weight: f64,
    pivot: f64,
    #[serde(skip)]
    pub(super) confidence: bool,
}

impl Default for Blend {
    fn default() -> Self {
        Self { intent: "equal", lexical_weight: 0.5, pivot: 60.0, confidence: false }
    }
}

impl Blend {
    #[inline]
    pub(super) fn score(self, lexical: usize, semantic: usize) -> f64 {
        let reciprocal = |r: usize| if r == 0 { 0.0 } else {
            (self.pivot + 1.0) / (self.pivot + r as f64)
        };
        // Keep equal-weight scores identical to the 0.11 ranker.
        (2.0 * self.lexical_weight) * reciprocal(lexical)
            + (2.0 * (1.0 - self.lexical_weight)) * reciprocal(semantic)
    }
}

const CLASSES: [&str; 6] = ["structured", "identifier", "question", "mixed", "long", "short"];

fn classify(plan: &Plan) -> Blend {
    let mut latin = false;
    let mut arabic = false;
    let mut identifier = false;
    let mut question = false;
    for (i, term) in plan.terms.iter().enumerate() {
        let mut letters = false;
        let mut digits = false;
        for c in term.chars() {
            latin |= c.is_ascii_alphabetic();
            arabic |= ('\u{600}'..='\u{6ff}').contains(&c) && c.is_alphabetic();
            digits |= c.is_numeric();
            letters |= c.is_alphabetic();
        }
        // Exclude plain numbers in longer questions from this shortcut.
        identifier |= digits && (letters || term.contains(['-', '.', '_']) || plan.terms.len() <= 2);
        question |= term.ends_with(['?', '؟']) || (i == 0 && matches!(term.as_str(),
            "why" | "how" | "who" | "what" | "when" | "which" | "where" |
            "why's" | "كيف" | "لماذا" | "ما" | "متى" | "أين" | "اين" | "هل" | "كم" | "ماذا"));
    }
    let (intent, lexical_weight, pivot) = if plan.structured {
        ("structured", 0.90, 60.0)
    } else if identifier {
        ("identifier", 0.95, 24.0)
    } else if question {
        ("question", 0.25, 12.0)
    } else if latin && arabic {
        ("mixed", 0.40, 20.0)
    } else if plan.terms.len() >= 4 {
        ("long", 0.35, 20.0)
    } else {
        ("short", 0.65, 32.0)
    };
    Blend { intent, lexical_weight, pivot, confidence: false }
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Model {
    format: String,
    weights: BTreeMap<String, f64>,
    #[serde(skip)]
    confidence: bool,
}

impl Model {
    fn parse(mut input: impl Read) -> Result<Self> {
        const LIMIT: u64 = 4096;
        let mut data = Vec::new();
        input.by_ref().take(LIMIT + 1).read_to_end(&mut data)?;
        ensure!(data.len() <= LIMIT as usize, "fusion model exceeds 4 KiB");
        let model: Self = serde_json::from_slice(&data).context("invalid fusion model")?;
        ensure!(model.format == "sift-fusion-v1", "unsupported fusion model");
        ensure!(model.weights.iter().all(|(name, value)| {
            CLASSES.contains(&name.as_str()) && (0.05..=0.95).contains(value)
        }), "unknown intent or lexical weight outside [0.05, 0.95]");
        Ok(model)
    }

    fn load() -> Result<Option<Self>> {
        let path = std::env::var_os("SIFT_FUSION_MODEL").filter(|s| !s.is_empty());
        let confidence = match std::env::var("SIFT_FUSION").as_deref() {
            Ok("adaptive") => false,
            Ok("confidence") => true,
            Ok("equal" | "") | Err(std::env::VarError::NotPresent) => {
                ensure!(path.is_none(), "SIFT_FUSION_MODEL requires SIFT_FUSION=adaptive or confidence");
                return Ok(None);
            }
            _ => anyhow::bail!("SIFT_FUSION must be equal, adaptive or confidence"),
        };
        let mut model = match path {
            Some(p) => Self::parse(File::open(p).context("open SIFT_FUSION_MODEL")?)?,
            None => Self::default(),
        };
        model.confidence = confidence;
        Ok(Some(model))
    }

    fn choose(&self, plan: &Plan) -> Blend {
        let mut blend = classify(plan);
        blend.confidence = self.confidence;
        if let Some(w) = self.weights.get(blend.intent) { blend.lexical_weight = *w; }
        blend
    }
}

pub(super) fn select(plan: &Plan) -> Result<Option<Blend>> {
    static MODEL: OnceLock<Result<Option<Model>, String>> = OnceLock::new();
    let config = MODEL.get_or_init(|| Model::load().map_err(|e| format!("{e:#}")))
        .as_ref().map_err(|e| anyhow!("{e}"))?;
    Ok(config.as_ref().map(|m| m.choose(plan)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::Search;

    fn plan(text: &str) -> Result<Plan> {
        Plan::parse(&Search { q:text.into(), ..Default::default() })
    }

    #[test]
    fn categories_preserve_query_semantics() -> Result<()> {
        for (q, intent) in [
            ("site:lab.example RTX 5090", "identifier"), ("0x800701b1", "identifier"),
            ("ما هي الثقوب السوداء", "question"), ("how does it work?", "question"),
            ("لماذا الشمس ساخنة؟", "question"), ("solar طاقة", "mixed"),
            ("one two three four", "long"), ("solar", "short"),
            ("optics -lecture", "structured"), ("record OR model", "structured"),
            ("intitle:5090", "structured"), ("\"red light\"", "structured"),
        ] {
            let p = plan(q)?;
            assert_eq!(classify(&p).intent, intent);
        }
        let id = classify(&plan("0x800701b1")?);
        assert!(id.score(1, 0) > id.score(0, 1));
        let q = classify(&plan("how to rank pages")?);
        assert!(q.score(1, 0) < q.score(0, 1));
        for i in 1..=1101 {
            assert_eq!(Blend::default().score(i, 0), 61.0 / (60.0 + i as f64));
        }
        Ok(())
    }

    #[test]
    fn local_model_validates_and_falls_back_per_intent() -> Result<()> {
        let model = Model::parse(br#"{"format":"sift-fusion-v1","weights":{"short":0.45}}"#.as_slice())?;
        assert_eq!(model.choose(&plan("garden")?).lexical_weight, 0.45);
        assert_eq!(model.choose(&plan("RTX 5090")?).lexical_weight, 0.95);
        for bad in [r#"{"format":"other","weights":{}}"#,
                    r#"{"format":"sift-fusion-v1","weights":{"short":1.5}}"#,
                    r#"{"format":"sift-fusion-v1","weights":{"unused":0.4}}"#] {
            assert!(Model::parse(bad.as_bytes()).is_err());
        }
        assert!(Model::parse(&vec![b' '; 4097][..]).is_err());
        Ok(())
    }
}
