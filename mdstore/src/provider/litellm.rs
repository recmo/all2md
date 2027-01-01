use std::time::Duration;

use anyhow::{Result, ensure};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;

use super::{
    InputType, Ranking, RerankResult, RetrievalProvider, validate_rerank_results, validate_vectors,
};

const EMBEDDING: &str = "local/qwen3-embedding-0.6b";
const RERANKER: &str = "local/qwen3-reranker-0.6b";
const QUERY_PREFIX: &str =
    "Instruct: Given a web search query, retrieve relevant passages that answer the query\nQuery: ";

#[derive(Debug)]
pub(crate) struct LiteLlm {
    base: String,
    client: reqwest::Client,
    timeout: Duration,
}

impl LiteLlm {
    pub(crate) fn new(base: String, timeout_seconds: u64) -> Self {
        Self {
            base: base.trim_end_matches('/').to_owned(),
            client: reqwest::Client::new(),
            timeout: Duration::from_secs(timeout_seconds),
        }
    }

    async fn post<T: serde::de::DeserializeOwned>(
        &self,
        endpoint: &str,
        body: serde_json::Value,
    ) -> Result<T> {
        Ok(self
            .client
            .post(format!("{}/{endpoint}", self.base))
            .timeout(self.timeout)
            .json(&body)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }
}

#[derive(Deserialize)]
struct Batch {
    data: Vec<Row>,
}

#[derive(Deserialize)]
struct Row {
    index: usize,
    embedding: Vec<f32>,
}

#[async_trait]
impl RetrievalProvider for LiteLlm {
    async fn embed(&self, input_type: InputType, input: &[String]) -> Result<Vec<Vec<f32>>> {
        if input.is_empty() {
            return Ok(Vec::new());
        }
        let texts: Vec<_> = input
            .iter()
            .map(|text| match input_type {
                InputType::Query => format!("{QUERY_PREFIX}{text}"),
                InputType::Document => text.clone(),
            })
            .collect();
        let mut batch: Batch = self
            .post(
                "embeddings",
                json!({
                    "model": EMBEDDING, "input": texts, "encoding_format":"float"
                }),
            )
            .await?;
        batch.data.sort_unstable_by_key(|row| row.index);
        ensure!(
            batch.data.iter().enumerate().all(|(i, row)| i == row.index),
            "unexpected embedding indices"
        );
        let vectors: Vec<_> = batch.data.into_iter().map(|row| row.embedding).collect();
        validate_vectors(&vectors, input.len(), self.dimensions())?;
        Ok(vectors)
    }

    async fn rerank(
        &self,
        query: &str,
        documents: &[String],
        top_n: usize,
    ) -> Result<Vec<RerankResult>> {
        if documents.is_empty() || top_n == 0 {
            return Ok(Vec::new());
        }
        let ranking: Ranking = self
            .post(
                "rerank",
                json!({
                    "model":RERANKER,"query":query,"documents":documents,
                    "top_n":top_n.min(documents.len()),"return_documents":false
                }),
            )
            .await?;
        validate_rerank_results(&ranking.results, documents.len(), top_n)?;
        Ok(ranking.results)
    }

    fn model(&self) -> &str {
        EMBEDDING
    }
    fn dimensions(&self) -> usize {
        1024
    }
    fn embedding_provider_identity(&self) -> String {
        format!("litellm:{EMBEDDING}:97b0c614be4d77ee51c0cef4e5f07c00f9eb65b3")
    }
}
