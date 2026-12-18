//! Real embedding runners for vContext, behind the core `Embedder` trait.
//!
//! This crate is the *second* implementor of the seam (the first being the
//! dependency-free `HashEmbedder` in `vctx-core`) — proof that swapping a
//! provider is: construct a different `dyn Embedder`, reindex, flip the
//! generation. Nothing else in the system knows or cares.
//!
//! Runner: `fastembed` — ONNX Runtime in-process, models auto-downloaded
//! from HuggingFace. No external services; fits the self-hosted promise.

use std::sync::Mutex;

use fastembed::{EmbeddingModel, TextEmbedding, TextInitOptions};
use vctx_core::embed::{Embedder, EmbedderInfo};
use vctx_core::Error;

/// A fastembed model plus its operational details. Model families differ in
/// ways the trait must absorb (widths; instruction prefixes), which is why
/// we pair the enum with metadata instead of exposing fastembed upstream.
pub struct ModelSpec {
    pub model: EmbeddingModel,
    /// Canonical id, stored on the embedding generation.
    pub id: &'static str,
    pub dims: usize,
    /// e5-family models require `query:` / `passage:` prefixes.
    pub prefix_query: Option<&'static str>,
    pub prefix_document: Option<&'static str>,
}

/// Parse the `VCTX_EMBEDDER` value (the runner's whole config surface).
pub fn spec_from_name(name: &str) -> Option<ModelSpec> {
    Some(match name {
        "bge-m3" | "BGE-M3" => ModelSpec {
            model: EmbeddingModel::BGEM3,
            id: "BAAI/bge-m3",
            dims: 1024,
            prefix_query: None,
            prefix_document: None,
        },
        "e5-small" => ModelSpec {
            model: EmbeddingModel::MultilingualE5Small,
            id: "intfloat/multilingual-e5-small",
            dims: 384,
            prefix_query: Some("query: "),
            prefix_document: Some("passage: "),
        },
        "e5-base" => ModelSpec {
            model: EmbeddingModel::MultilingualE5Base,
            id: "intfloat/multilingual-e5-base",
            dims: 768,
            prefix_query: Some("query: "),
            prefix_document: Some("passage: "),
        },
        "bge-small" => ModelSpec {
            model: EmbeddingModel::BGESmallENV15,
            id: "BAAI/bge-small-en-v1.5",
            dims: 384,
            prefix_query: None,
            prefix_document: None,
        },
        _ => return None,
    })
}

/// In-process ONNX embedder. `Mutex` around the session keeps the trait's
/// `Sync` bound (ONNX sessions are not `Sync`); the write path serializes
/// per model, which is exactly what a CPU embedder wants anyway. For
/// high-ingest deployments this whole call moves behind the job queue —
/// callers are already indifferent to where embedding happens.
pub struct FastEmbedder {
    inner: Mutex<TextEmbedding>,
    spec: ModelSpec,
}

impl FastEmbedder {
    /// Loads (or downloads on first run) the model. Progress goes to stderr
    /// via fastembed — startup visibility is intentional: first boot pulls
    /// hundreds of MB.
    pub fn new(spec: ModelSpec) -> Result<Self, Error> {
        let inner = TextEmbedding::try_new(TextInitOptions::new(spec.model.clone()))
            .map_err(|e| Error::Backend(format!("loading {}: {e}", spec.id)))?;
        Ok(Self {
            inner: Mutex::new(inner),
            spec,
        })
    }
}

impl Embedder for FastEmbedder {
    fn info(&self) -> EmbedderInfo {
        EmbedderInfo {
            provider: "fastembed".into(),
            model: self.spec.id.into(),
            dims: self.spec.dims,
            normalized: true,
        }
    }

    fn embed_documents(&self, texts: &[String]) -> vctx_core::Result<Vec<Vec<f32>>> {
        let prefixed: Vec<String>;
        let refs: Vec<&str> = match self.spec.prefix_document {
            Some(p) => {
                prefixed = texts.iter().map(|t| format!("{p}{t}")).collect();
                prefixed.iter().map(String::as_str).collect()
            }
            None => texts.iter().map(String::as_str).collect(),
        };
        self.embed(&refs)
    }

    fn embed_query(&self, text: &str) -> vctx_core::Result<Vec<f32>> {
        let owned;
        let refs: Vec<&str> = match self.spec.prefix_query {
            Some(p) => {
                owned = format!("{p}{text}");
                vec![owned.as_str()]
            }
            None => vec![text],
        };
        self.embed(&refs)?
            .into_iter()
            .next()
            .ok_or_else(|| Error::Backend("embedder returned no vector".into()))
    }
}

impl FastEmbedder {
    fn embed(&self, texts: &[&str]) -> vctx_core::Result<Vec<Vec<f32>>> {
        let mut model = self
            .inner
            .lock()
            .map_err(|_| Error::Backend("embedder poisoned".into()))?;
        model
            .embed(texts, Some(16))
            .map_err(|e| Error::Backend(format!("embedding failed: {e}")))
    }
}
