use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Instant;

use anyhow::Context;
use serde::Serialize;

use crate::{
    chunk::Chunk,
    config::Config,
    markdown::{Edge, ParsedPage},
    provider::{InputType, RetrievalProvider, validate_rerank_results, validate_vectors},
    vectors::cosine,
};

#[derive(Debug, Clone)]
/// Immutable exact, vector, and graph retrieval index.
pub(crate) struct SearchIndex {
    /// Indexed chunks in deterministic repository order.
    pub chunks: Vec<IndexedChunk>,
    document_frequency: HashMap<String, usize>,
    graph: HashMap<String, BTreeSet<String>>,
    first_chunk: HashMap<String, usize>,
}

#[derive(Debug, Clone)]
/// Searchable fields and optional vector for one chunk.
pub(crate) struct IndexedChunk {
    /// Repository-relative page path.
    pub path: String,
    /// Source excerpt and embedding context.
    pub chunk: Chunk,
    title: Arc<str>,
    /// Lowercase text for case-insensitive phrase matching.
    pub search_text: String,
    /// BM25F term frequencies after field weighting and length normalization.
    terms: HashMap<String, f64>,
    /// Valid sidecar vector, when available.
    pub vector: Option<Vec<f32>>,
}

/// Prebuilt chunks and optional vectors keyed by page path.
pub(crate) type PageChunks = HashMap<String, Vec<(Chunk, Option<Vec<f32>>)>>;

#[derive(Debug, Clone, Serialize)]
/// Ranked source excerpts and retrieval warnings.
pub struct SearchResponse {
    /// Git commit used for retrieval and excerpt rendering.
    pub commit: String,
    /// Results in final rank order.
    pub results: Vec<SearchResult>,
    /// Retrieval components that failed or returned invalid data.
    pub degraded: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
/// One ranked source excerpt, ready to read or edit.
pub struct SearchResult {
    /// Repository-rooted path with an inclusive line range.
    pub path: String,
    /// Source lines with neighbor-based hashline anchors.
    pub excerpt: String,
}

#[derive(Debug)]
pub(crate) struct RankedSearchResponse {
    pub results: Vec<RankedSearchResult>,
    pub degraded: Vec<String>,
}

#[derive(Debug)]
pub(crate) struct RankedSearchResult {
    pub path: String,
    pub start_line: usize,
    pub end_line: usize,
}

impl SearchIndex {
    #[must_use]
    /// Builds a deterministic index from validated pages and sidecar vectors.
    pub(crate) fn build(
        parsed: &HashMap<String, ParsedPage>,
        edges: &[Edge],
        page_chunks: PageChunks,
    ) -> Self {
        let mut chunks = Vec::new();
        let mut frequencies = Vec::new();
        let mut totals = [0_usize; 5];
        let mut populated = [0_usize; 5];
        let mut first_chunk = HashMap::new();
        let mut page_chunks: Vec<_> = page_chunks.into_iter().collect();
        page_chunks.sort_by(|left, right| left.0.cmp(&right.0));
        for (path, mut values) in page_chunks {
            let Some(page) = parsed.get(&path) else {
                continue;
            };
            values.sort_by(|left, right| {
                left.0
                    .start_line
                    .cmp(&right.0.start_line)
                    .then_with(|| left.0.end_line.cmp(&right.0.end_line))
                    .then_with(|| left.0.text.cmp(&right.0.text))
            });
            let mut metadata = page.metadata.clone();
            let title = metadata
                .as_object_mut()
                .and_then(|fields| fields.remove("title"));
            let title = title
                .as_ref()
                .and_then(|value| value.as_str())
                .unwrap_or("");
            let folded_title: Arc<str> = title.to_lowercase().into();
            let metadata = metadata.to_string();
            for (chunk, vector) in values {
                // A missing title falls back to the path or H1 in the parser.
                let mut headings = chunk.heading.as_slice();
                if headings.first().is_some_and(|h| h == title) {
                    headings = &headings[1..];
                }
                let heading = headings.join(" ");
                let fields = [
                    if title == path { "" } else { title },
                    &path,
                    &heading,
                    &metadata,
                    &chunk.text,
                ];
                let mut terms = HashMap::new();
                let mut lengths = [0; 5];
                for (i, field) in fields.iter().enumerate() {
                    for term in tokenize(field) {
                        terms.entry(term).or_insert([0_u32; 5])[i] += 1;
                        lengths[i] += 1;
                    }
                    totals[i] += lengths[i];
                    populated[i] += usize::from(lengths[i] > 0);
                }
                frequencies.push((lengths, terms));
                let search_text = fields.join("\n").to_lowercase();
                first_chunk.entry(path.clone()).or_insert(chunks.len());
                chunks.push(IndexedChunk {
                    path: path.clone(),
                    chunk,
                    title: Arc::clone(&folded_title),
                    search_text,
                    terms: HashMap::new(),
                    vector,
                });
            }
        }
        let mut document_frequency = HashMap::new();
        // BM25F weights in field order: title, path, heading, metadata, body.
        let weights = [4.0, 2.5, 3.0, 1.5, 1.0];
        for (chunk, (lengths, terms)) in chunks.iter_mut().zip(frequencies) {
            let normalized: [f64; 5] = std::array::from_fn(|i| {
                let relative = lengths[i] as f64 * populated[i] as f64 / totals[i].max(1) as f64;
                weights[i] / 0.75_f64.mul_add(relative, 0.25)
            });
            for (term, counts) in terms {
                *document_frequency.entry(term.clone()).or_insert(0) += 1;
                let frequency = counts
                    .into_iter()
                    .zip(normalized)
                    .map(|(hits, weight)| weight * f64::from(hits))
                    .sum();
                chunk.terms.insert(term, frequency);
            }
        }
        let mut graph: HashMap<String, BTreeSet<String>> = HashMap::new();
        for edge in edges {
            graph
                .entry(edge.source.clone())
                .or_default()
                .insert(edge.target.clone());
            graph
                .entry(edge.target.clone())
                .or_default()
                .insert(edge.source.clone());
        }
        Self {
            chunks,
            document_frequency,
            graph,
            first_chunk,
        }
    }

    /// Fuses lexical, vector and graph matches, optionally reranks, then selects diverse excerpts.
    pub(crate) async fn search(
        self: &Arc<Self>,
        config: &Config,
        provider: &dyn RetrievalProvider,
        query: &str,
        variants: &[String],
        rerank: bool,
    ) -> anyhow::Result<RankedSearchResponse> {
        let formulations: Vec<String> = std::iter::once(query.to_owned())
            .chain(
                variants
                    .iter()
                    .filter(|value| !value.trim().is_empty())
                    .cloned(),
            )
            .collect();
        let exact_index = Arc::clone(self);
        let exact_config = config.clone();
        let exact_formulations = formulations.clone();
        let exact = retrieval_task(move || {
            let mut scores: HashMap<usize, f64> = HashMap::new();
            for formulation in &exact_formulations {
                for (rank, (index, _)) in exact_index
                    .bm25f(formulation)
                    .into_iter()
                    .take(exact_config.search.candidates)
                    .enumerate()
                {
                    *scores.entry(index).or_default() +=
                        1.0 / (exact_config.search.rrf_k + rank as f64 + 1.0);
                }
            }
            scores
        });
        let embed = async {
            let start = Instant::now();
            let result = provider.embed(InputType::Query, &formulations).await;
            (result, start.elapsed().as_millis() as u64)
        };
        let (scores, (embeddings, embed_ms)) = tokio::join!(exact, embed);
        let mut scores = scores?;
        let mut degraded = Vec::new();
        let query_vectors = match embeddings {
            Ok(query_vectors) => {
                match validate_vectors(&query_vectors, formulations.len(), provider.dimensions()) {
                    Ok(()) => Some(query_vectors),
                    Err(error) => {
                        degraded.push(format!("embedding: {error}"));
                        None
                    }
                }
            }
            Err(error) => {
                degraded.push(format!("embedding: {error}"));
                None
            }
        };
        let vector_index = Arc::clone(self);
        let vector_config = config.clone();
        let mut ranked = retrieval_task(move || {
            if let Some(query_vectors) = query_vectors {
                for vector in &query_vectors {
                    for (rank, (index, _)) in vector_index
                        .vector(vector)
                        .into_iter()
                        .take(vector_config.search.candidates)
                        .enumerate()
                    {
                        *scores.entry(index).or_default() +=
                            1.0 / (vector_config.search.rrf_k + rank as f64 + 1.0);
                    }
                }
            }
            vector_index.add_graph_signals(&vector_config, &mut scores);
            let mut ranked: Vec<(usize, f64)> = scores.into_iter().collect();
            ranked.sort_by(|a, b| {
                b.1.total_cmp(&a.1)
                    .then_with(|| vector_index.chunk_order(a.0, b.0))
            });
            ranked.truncate(vector_config.search.candidates);
            ranked
        })
        .await?;
        let mut rerank_ms = None;
        if rerank && !ranked.is_empty() {
            let documents: Vec<_> = ranked
                .iter()
                .map(|(index, _)| self.chunks[*index].chunk.text.clone())
                .collect();
            // Request every score so diversity selection can promote passages
            // beyond the first page without mixing Qwen and fusion scores.
            let start = Instant::now();
            let results = provider
                .rerank(query, &documents, documents.len())
                .await
                .and_then(|results| {
                    validate_rerank_results(&results, documents.len(), documents.len())?;
                    Ok(results)
                });
            rerank_ms = Some(start.elapsed().as_millis() as u64);
            match results {
                Ok(results) => {
                    for result in results {
                        ranked[result.index].1 = result.relevance_score;
                    }
                    // Preserve fusion order for equal scores.
                    ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
                }
                Err(error) => degraded.push(format!("rerank: {error}")),
            }
        }
        tracing::info!(
            embed_ms,
            rerank_ms,
            formulations = formulations.len(),
            candidates = ranked.len(),
            "search provider timings"
        );
        let index = Arc::clone(self);
        let limit = config.search.limit;
        let results = retrieval_task(move || index.diverse_results(&ranked, limit)).await?;
        Ok(RankedSearchResponse { results, degraded })
    }

    fn diverse_results(&self, ranked: &[(usize, f64)], limit: usize) -> Vec<RankedSearchResult> {
        struct Candidate {
            rank: usize,
            result: RankedSearchResult,
            redundancy: f64,
        }
        // Chunk indices follow path and source order. Split fragments can
        // cover the same lines; represent each union by its strongest match.
        let mut order: Vec<_> = (0..ranked.len()).collect();
        order.sort_unstable_by_key(|&rank| ranked[rank].0);
        let mut candidates: Vec<Candidate> = Vec::new();
        for rank in order {
            let item = &self.chunks[ranked[rank].0];
            if let Some(previous) = candidates.last_mut()
                && previous.result.path == item.path
                && item.chunk.start_line <= previous.result.end_line
            {
                previous.result.end_line = previous.result.end_line.max(item.chunk.end_line);
                previous.rank = previous.rank.min(rank);
                continue;
            }
            candidates.push(Candidate {
                rank,
                result: RankedSearchResult {
                    path: item.path.clone(),
                    start_line: item.chunk.start_line,
                    end_line: item.chunk.end_line,
                },
                redundancy: 0.0,
            });
        }
        // Maximal marginal relevance. Keep the first hit and penalize
        // similarity to the most redundant prior hit, without a page quota.
        let mut results = Vec::new();
        let penalty = ranked.first().map_or(0.0, |(_, score)| 0.25 * score.abs());
        for _ in 0..limit.min(candidates.len()) {
            let score = |c: &Candidate| penalty.mul_add(-c.redundancy, ranked[c.rank].1);
            let best = candidates
                .iter()
                .enumerate()
                .max_by(|(_, a), (_, b)| {
                    score(a)
                        .total_cmp(&score(b))
                        .then_with(|| b.rank.cmp(&a.rank))
                })
                .unwrap()
                .0;
            let chosen = candidates.swap_remove(best);
            let selected = &self.chunks[ranked[chosen.rank].0];
            results.push(chosen.result);
            if results.len() == limit {
                break;
            }
            for candidate in &mut candidates {
                let other = &self.chunks[ranked[candidate.rank].0];
                // Squaring positive cosine concentrates the penalty on near duplicates.
                let similarity = match (&selected.vector, &other.vector) {
                    _ if selected.chunk.text == other.chunk.text => 1.0,
                    (Some(a), Some(b)) => cosine(a, b).max(0.0).powi(2),
                    _ => 0.0,
                };
                let redundancy = if selected.path == other.path {
                    (1.0 + similarity) / 2.0
                } else {
                    similarity
                };
                candidate.redundancy = candidate.redundancy.max(redundancy);
            }
        }
        results
    }

    fn bm25f(&self, query: &str) -> Vec<(usize, f64)> {
        let query_terms: BTreeSet<String> = tokenize(query).into_iter().collect();
        let phrase = query.to_lowercase();
        let count = self.chunks.len() as f64;
        let mut output = Vec::new();
        for (index, chunk) in self.chunks.iter().enumerate() {
            let mut score = 0.0;
            for term in &query_terms {
                let Some(&frequency) = chunk.terms.get(term) else {
                    continue;
                };
                let df = self.document_frequency[term] as f64;
                let idf = ((count - df + 0.5) / (df + 0.5)).ln_1p();
                score += idf * frequency * 2.2 / (frequency + 1.2);
            }
            if chunk.title.as_ref() == phrase {
                score += 4.0;
            } else if chunk.search_text.contains(&phrase) {
                score += 2.0;
            }
            if score > 0.0 {
                output.push((index, score));
            }
        }
        output.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| self.chunk_order(a.0, b.0)));
        output
    }

    fn vector(&self, query: &[f32]) -> Vec<(usize, f64)> {
        let mut output: Vec<_> = self
            .chunks
            .iter()
            .enumerate()
            .filter_map(|(index, chunk)| {
                chunk
                    .vector
                    .as_ref()
                    .map(|vector| (index, cosine(query, vector)))
            })
            .collect();
        output.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| self.chunk_order(a.0, b.0)));
        output
    }

    fn chunk_order(&self, left: usize, right: usize) -> std::cmp::Ordering {
        let left = &self.chunks[left];
        let right = &self.chunks[right];
        left.path
            .cmp(&right.path)
            .then_with(|| left.chunk.start_line.cmp(&right.chunk.start_line))
            .then_with(|| left.chunk.end_line.cmp(&right.chunk.end_line))
            .then_with(|| left.chunk.text.cmp(&right.chunk.text))
    }

    fn add_graph_signals(&self, config: &Config, scores: &mut HashMap<usize, f64>) {
        let page_scores: HashMap<String, f64> =
            scores
                .iter()
                .fold(HashMap::new(), |mut output, (index, score)| {
                    output
                        .entry(self.chunks[*index].path.clone())
                        .and_modify(|value| *value = value.max(*score))
                        .or_insert(*score);
                    output
                });
        let mut additions = Vec::new();
        for (path, score) in page_scores {
            let Some(neighbors) = self.graph.get(&path) else {
                continue;
            };
            let normalization = (neighbors.len().max(1) as f64).sqrt();
            for neighbor in neighbors {
                if let Some(index) = self.first_chunk.get(neighbor) {
                    additions.push((*index, score * config.search.graph_weight / normalization));
                }
            }
        }
        for (index, score) in additions {
            *scores.entry(index).or_default() += score;
        }
    }
}

async fn retrieval_task<T: Send + 'static>(
    operation: impl FnOnce() -> T + Send + 'static,
) -> anyhow::Result<T> {
    tokio::task::spawn_blocking(operation)
        .await
        .context("retrieval task failed")
}

fn tokenize(text: &str) -> Vec<String> {
    text.split(|character: char| !character.is_alphanumeric())
        .filter(|term| term.len() > 1)
        .map(str::to_lowercase)
        .collect()
}
