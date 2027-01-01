use std::time::Duration;

use anyhow::{Result, ensure};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;

use super::{
    InputType, RerankResult, RetrievalProvider, validate_rerank_results, validate_vectors,
};

const BATCH_SIZE: usize = 128;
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
struct Ranking {
    results: Vec<RerankResult>,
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
        let mut vectors = Vec::with_capacity(input.len());
        for items in input.chunks(BATCH_SIZE) {
            let texts: Vec<_> = items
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
                batch.data.len() == items.len()
                    && batch.data.iter().enumerate().all(|(i, row)| i == row.index),
                "unexpected embedding indices"
            );
            vectors.extend(batch.data.into_iter().map(|row| row.embedding));
        }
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
        let mut results = Vec::new();
        for (batch, items) in documents.chunks(BATCH_SIZE).enumerate() {
            let ranking: Ranking = self
                .post(
                    "rerank",
                    json!({
                        "model": RERANKER, "query": query, "documents": items,
                        "top_n": top_n.min(items.len()), "return_documents": false
                    }),
                )
                .await?;
            validate_rerank_results(&ranking.results, items.len(), top_n)?;
            for mut result in ranking.results {
                result.index += batch * BATCH_SIZE;
                results.push(result);
            }
        }
        // Qwen scores each query/document pair independently across batches.
        results.sort_by(|a, b| b.relevance_score.total_cmp(&a.relevance_score));
        results.truncate(top_n);
        Ok(results)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ApplyEditsRequest, EditOperation, Store};
    use axum::{Json, Router, routing::post};
    use serde_json::Value;
    use std::sync::Arc;

    #[tokio::test]
    async fn index_reopen_and_search_without_a_worker() -> Result<()> {
        let (sent, calls) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new()
            .route(
                "/v1/embeddings",
                post(|Json(body): Json<Value>| async move {
                    assert_eq!(body["model"], EMBEDDING);
                    let text = body["input"][0].as_str().unwrap();
                    assert!(text == format!("{QUERY_PREFIX}Paris") || text.contains("France"));
                    let mut embedding = vec![0.0; 1024];
                    embedding[usize::from(text.contains("railway"))] = 1.0;
                    Json(json!({"data":[{"index":0,"embedding":embedding}]}))
                }),
            )
            .route(
                "/v1/rerank",
                post(move |Json(body): Json<Value>| {
                    sent.send(()).unwrap();
                    async move {
                        assert_eq!(body["model"], RERANKER);
                        assert_eq!(body["query"], "Paris");
                        assert_eq!(body["top_n"], 3);
                        assert!(body["documents"][0].as_str().unwrap().contains("capital"));
                        Json(json!({"results":[
                            {"index":0,"relevance_score":0.90},
                            {"index":1,"relevance_score":0.89},
                            {"index":2,"relevance_score":0.88}
                        ]}))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}/v1", listener.local_addr()?);
        let gateway = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (dir, fixture) = crate::store::artifacts::tests::fixture();
        drop(fixture);
        let open =
            || Store::open_with_provider(dir.path(), Arc::new(LiteLlm::new(base.clone(), 5)));
        let store = open()?;
        store.apply_edits(&ApplyEditsRequest {
            summary: "Index a page".into(),
            edits: vec![EditOperation::Append {
                path: "recording.md".into(),
                anchor: None,
                content: "## Paris\nThe capital of France.\n\n## Geography\nParis is in France.\n\n## Travel\nA railway links Paris to southern France.\n".into(),
            }],
            expected_commit: None,
            moves: vec![],
        })?;
        store.reindex_missing().await?;
        drop(store);
        let store = open()?;
        assert_eq!(store.status()?.vectors_ready, 3);
        assert!(store.jobs()?.is_empty());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/mcp", listener.local_addr()?);
        let server = tokio::spawn(crate::serve_listener(listener, store));
        for arguments in [
            json!({"query":"Paris"}),
            json!({"query":"Paris","rerank":true}),
        ] {
            let response: Value = reqwest::Client::new()
                .post(&url)
                .json(&json!({
                    "jsonrpc":"2.0", "id":1, "method":"tools/call",
                    "params":{"name":"search","arguments":arguments}
                }))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            let result = &response["result"]["structuredContent"];
            assert_eq!(result["degraded"], json!([]));
            let hits = result["results"].as_array().unwrap();
            assert_eq!(hits.len(), 3);
            // The heading wins, then a different topic beats a redundant passage.
            assert!(hits[0]["excerpt"].as_str().unwrap().contains("capital"));
            assert!(hits[1]["excerpt"].as_str().unwrap().contains("railway"));
            assert_eq!(calls.len(), usize::from(arguments["rerank"] == true));
        }
        server.abort();
        gateway.abort();
        Ok(())
    }
}
