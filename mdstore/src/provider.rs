pub(crate) mod litellm;

use anyhow::{Result, bail};
use async_trait::async_trait;
use serde::Deserialize;

#[async_trait]
/// Supplies query/document embeddings and final reranking.
pub trait RetrievalProvider: Send + Sync {
    /// Embeds inputs in the provider mode appropriate to their role.
    async fn embed(&self, input_type: InputType, input: &[String]) -> Result<Vec<Vec<f32>>>;
    /// Reranks candidate documents for the original query.
    async fn rerank(
        &self,
        query: &str,
        documents: &[String],
        top_n: usize,
    ) -> Result<Vec<RerankResult>>;
    /// Returns the embedding model identifier.
    fn model(&self) -> &str;
    /// Returns the embedding vector dimensions.
    fn dimensions(&self) -> usize;
    /// Returns a credential-free embedding backend identity.
    fn embedding_provider_identity(&self) -> String;
}

#[derive(Debug, Clone, Copy)]
/// Provider input mode for embedding requests.
pub enum InputType {
    /// Search query or caller-supplied query variant.
    Query,
    /// Persisted document chunk.
    Document,
}

pub(crate) fn validate_vectors(
    vectors: &[Vec<f32>],
    expected_count: usize,
    dimensions: usize,
) -> Result<()> {
    if vectors.len() != expected_count
        || vectors.iter().any(|vector| {
            vector.len() != dimensions || vector.iter().any(|value| !value.is_finite())
        })
    {
        bail!("embedding response has unexpected count, dimensions, or non-finite values");
    }
    Ok(())
}

pub(crate) fn validate_rerank_results(
    results: &[RerankResult],
    document_count: usize,
    top_n: usize,
) -> Result<()> {
    let expected = document_count.min(top_n);
    if results.len() != expected {
        bail!(
            "rerank response has {} results; expected {expected}",
            results.len()
        );
    }
    let mut seen = vec![false; document_count];
    for result in results {
        if result.index >= document_count {
            bail!(
                "rerank response index {} is outside {document_count} documents",
                result.index
            );
        }
        if !result.relevance_score.is_finite() {
            bail!("rerank response contains a non-finite score");
        }
        if std::mem::replace(&mut seen[result.index], true) {
            bail!("rerank response contains duplicate index {}", result.index);
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Deserialize)]
/// One provider reranking result.
pub struct RerankResult {
    /// Index into the submitted document array.
    pub index: usize,
    /// Provider relevance score.
    pub relevance_score: f64,
}
