//! The embedding seam.
//!
//! [`Embedder`] is THE swap point for all embedding technology: the runner
//! (in-process ONNX, Ollama, a hosted API) and the model are deployment
//! config, not code. Every vector in storage belongs to an
//! *embedding generation* tagged with `provider/model/dims`; search only
//! ever queries the active generation, so swapping models is "build a new
//! generation, re-embed, flip a pointer" — never a mixed-index corruption.
//!
//! The POC ships [`HashEmbedder`]: a deterministic, dependency-free
//! hashed-BoW embedder. It is *not* semantic — it exists so the entire
//! pipeline (chunk → embed → pgvector → RRF) is real, tested and swappable
//! offline. Drop in `fastembed` (e.g. BGE-M3) as a second implementor
//! without touching anything else.

use crate::{Error, Result};

/// Metadata identifying an embedder; persisted on every embedding
/// generation so stored vectors can always be traced to their producer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbedderInfo {
    pub provider: String,
    pub model: String,
    pub dims: usize,
    /// Whether vectors are L2-normalized (cosine distance assumption).
    pub normalized: bool,
}

/// Document and query embedding are separate methods because many models
/// (Qwen3-Embedding, e5) want an instruction prefix on *queries only*.
///
/// Sync on purpose: real runners (fastembed/ONNX) are sync CPU/GPU code and
/// belong on `spawn_blocking`; the async layer wraps this trait.
pub trait Embedder: Send + Sync {
    fn info(&self) -> EmbedderInfo;

    /// Embed passages for storage.
    fn embed_documents(&self, texts: &[String]) -> Result<Vec<Vec<f32>>>;

    /// Embed a search query.
    fn embed_query(&self, text: &str) -> Result<Vec<f32>>;
}

/// Deterministic feature-hashing embedder (unigrams + bigrams, FNV-1a).
/// Zero dependencies, offline, stable across runs and platforms — a
/// legitimate dev/test provider and a worst-case baseline to measure real
/// models against.
pub struct HashEmbedder {
    dims: usize,
}

impl Default for HashEmbedder {
    fn default() -> Self {
        Self::new(256)
    }
}

impl HashEmbedder {
    pub fn new(dims: usize) -> Self {
        assert!(dims >= 64, "too few dims to hash into meaningfully");
        Self { dims }
    }
}

impl Embedder for HashEmbedder {
    fn info(&self) -> EmbedderInfo {
        EmbedderInfo {
            provider: "hash".into(),
            model: "fnv-bow-uni-bi".into(),
            dims: self.dims,
            normalized: true,
        }
    }

    fn embed_documents(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|t| self.embed_one(t)).collect())
    }

    fn embed_query(&self, text: &str) -> Result<Vec<f32>> {
        Ok(self.embed_one(text))
    }
}

impl HashEmbedder {
    fn embed_one(&self, text: &str) -> Vec<f32> {
        let mut v = vec![0f32; self.dims];
        let tokens: Vec<String> = tokenize(text).collect();
        for (i, tok) in tokens.iter().enumerate() {
            add_feature(&mut v, self.dims, tok);
            // Character trigrams give sub-word overlap, so morphological
            // variants ("rollback" / "roll back") stay near each other.
            let padded = format!("^{tok}$");
            for w in padded.as_bytes().windows(3) {
                add_feature(&mut v, self.dims, &String::from_utf8_lossy(w));
            }
            if let Some(next) = tokens.get(i + 1) {
                add_feature(&mut v, self.dims, &format!("{tok}_{next}"));
            }
        }
        l2_normalize(&mut v);
        v
    }
}

fn tokenize(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_lowercase())
}

fn add_feature(v: &mut [f32], dims: usize, feature: &str) {
    let h = fnv1a64(feature.as_bytes());
    let idx = (h % dims as u64) as usize;
    // A second hash picks the sign, halving collision noise (hashing trick).
    let sign = if (fnv1a64(&h.to_le_bytes()) & 1) == 0 {
        1.0
    } else {
        -1.0
    };
    v[idx] += sign;
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn l2_normalize(v: &mut [f32]) {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > f32::EPSILON {
        for x in v.iter_mut() {
            *x /= norm;
        }
    }
}

/// Serialize a vector the way pgvector wants it: `[0.1,0.2,...]`.
pub fn to_pgvector_literal(v: &[f32]) -> String {
    let mut s = String::with_capacity(v.len() * 12 + 2);
    s.push('[');
    for (i, x) in v.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!("{x}"));
    }
    s.push(']');
    s
}

/// Validate that a vector matches the generation it is about to enter.
pub fn check_dims(v: &[f32], expected: usize) -> Result<()> {
    if v.len() != expected {
        return Err(Error::Backend(format!(
            "embedder produced {} dims, generation expects {expected}",
            v.len()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_across_calls() {
        let e = HashEmbedder::default();
        let a = e.embed_query("rollback a deploy").unwrap();
        let b = e.embed_query("rollback a deploy").unwrap();
        assert_eq!(a, b);
        assert_eq!(a.len(), 256);
    }

    #[test]
    fn similar_texts_score_closer_than_random() {
        let e = HashEmbedder::default();
        let q = e.embed_query("how to rollback a deploy").unwrap();
        let close = e.embed_query("roll back the deployment safely").unwrap();
        let far = e.embed_query("banana recipe smoothie blender").unwrap();
        let sim = |a: &[f32], b: &[f32]| -> f32 { a.iter().zip(b).map(|(x, y)| x * y).sum() };
        assert!(sim(&q, &close) > sim(&q, &far));
    }

    #[test]
    fn pgvector_literal_roundtrips_shape() {
        let lit = to_pgvector_literal(&[0.5, -0.25]);
        assert!(lit.starts_with('[') && lit.ends_with(']'));
        assert_eq!(lit[1..lit.len() - 1].split(',').count(), 2);
    }
}
