use fastembed::{EmbeddingModel, InitOptions, TextEmbedding};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

#[derive(Serialize, Deserialize, Clone)]
pub struct RagChunk {
    pub id: i64,
    pub content: String,
    pub source: String,
    pub embedding: Vec<f32>,
}

pub struct VectorStore {
    // We use a Mutex for the embedding model because it's not thread-safe or we want to serialize calls
    model: Mutex<TextEmbedding>,
    // SQLite connection for persistence and FTS5 search
    conn: Mutex<Connection>,
    // In-memory cache of all chunks for fast vector scanning
    // RwLock allows multiple readers (searches) at once
    chunks: RwLock<Vec<RagChunk>>,
}

impl VectorStore {
    pub fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let start = Instant::now();
        tracing::debug!("[RAG] Initializing VectorStore...");

        let mut opts = InitOptions::new(EmbeddingModel::AllMiniLML6V2);
        opts.show_download_progress = false;

        // WORKAROUND: hf-mirror.com and similar mirrors often strip the `Content-Range` header on 200 OK
        // responses, which crashes the rust `hf-hub` crate used by `fastembed`.
        // If the user has a proxy configured, we can temporarily unset HF_ENDPOINT to download locally.
        let hf_endpoint = std::env::var("HF_ENDPOINT").unwrap_or_default();
        let has_proxy = std::env::var("https_proxy").is_ok()
            || std::env::var("all_proxy").is_ok()
            || std::env::var("HTTP_PROXY").is_ok();

        if hf_endpoint.contains("hf-mirror") && has_proxy {
            tracing::warn!("[RAG] Temporarily unsetting HF_ENDPOINT to bypass download bug, relying on system proxy...");
            std::env::remove_var("HF_ENDPOINT");
        }

        let model_res = TextEmbedding::try_new(opts);

        // Restore HF_ENDPOINT
        if !hf_endpoint.is_empty() {
            std::env::set_var("HF_ENDPOINT", hf_endpoint);
        }

        let model = match model_res {
            Ok(m) => m,
            Err(e) => {
                if e.to_string().contains("Content-Range") {
                    eprintln!("======================================================");
                    eprintln!("❌ RAG Initialization Error: Failed to download embedding model.");
                    eprintln!("This is caused by your HF_ENDPOINT stripping the 'Content-Range'");
                    eprintln!("header which is strictly required by the underlying hf-hub crate.");
                    eprintln!("Workarounds:");
                    eprintln!(" 1. Run with a proxy and bypass the mirror:");
                    eprintln!("    env HF_ENDPOINT= cargo run");
                    eprintln!(" 2. Download 'Qdrant/all-MiniLM-L6-v2-onnx' manually into:");
                    eprintln!("    ~/.cache/huggingface/hub/");
                    eprintln!("======================================================");
                }
                return Err(e.into());
            }
        };

        // Open a SQLite connection for hybrid search
        let conn = Connection::open(".rusty_claw_memory.db")?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;",
        )?;

        // Initialize the tables
        // 1. chunks: The source of truth
        conn.execute(
            "CREATE TABLE IF NOT EXISTS chunks (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                content TEXT NOT NULL,
                source TEXT NOT NULL,
                embedding_json TEXT NOT NULL
            )",
            [],
        )?;

        // 2. chunks_fts: The keyword search index (external content table)
        conn.execute(
            "CREATE VIRTUAL TABLE IF NOT EXISTS chunks_fts USING fts5(
                content,
                content_rowid UNINDEXED
            )",
            [],
        )?;

        // 3. Triggers to keep FTS in sync
        conn.execute(
            "CREATE TRIGGER IF NOT EXISTS chunks_ai AFTER INSERT ON chunks BEGIN
              INSERT INTO chunks_fts(content, content_rowid) VALUES (new.content, new.id);
            END;",
            [],
        )?;
        conn.execute(
            "CREATE TRIGGER IF NOT EXISTS chunks_ad AFTER DELETE ON chunks BEGIN
              DELETE FROM chunks_fts WHERE content_rowid = old.id;
            END;",
            [],
        )?;

        // Load all chunks into memory
        let mut loaded_chunks = Vec::new();
        let mut stmt = conn.prepare("SELECT id, content, source, embedding_json FROM chunks")?;
        let rows = stmt.query_map([], |row| {
            let id: i64 = row.get(0)?;
            let content: String = row.get(1)?;
            let source: String = row.get(2)?;
            let embedding_json: String = row.get(3)?;
            let embedding: Vec<f32> = serde_json::from_str(&embedding_json).unwrap_or_default();
            Ok(RagChunk {
                id,
                content,
                source,
                embedding,
            })
        })?;

        for chunk in rows {
            loaded_chunks.push(chunk?);
        }

        // Drop the statement to release the borrow on conn
        drop(stmt);

        tracing::debug!(
            "[RAG] Loaded {} chunks into memory in {}ms",
            loaded_chunks.len(),
            start.elapsed().as_millis()
        );

        Ok(Self {
            model: Mutex::new(model),
            conn: Mutex::new(conn),
            chunks: RwLock::new(loaded_chunks),
        })
    }

    /// Insert a chunk into the vector store.
    /// Runs embedding computation and SQLite writes on a blocking thread
    /// to avoid stalling the tokio runtime.
    pub async fn insert_chunk(
        self: &Arc<Self>,
        content: String,
        source: String,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.insert_chunk_blocking(content, source))
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?
    }

    fn insert_chunk_blocking(
        &self,
        content: String,
        source: String,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let documents = vec![content.clone()];

        // Generate embedding (CPU-intensive)
        let embedding = {
            let mut model = self.model.lock().unwrap();
            let embeddings = model.embed(documents, None)?;
            embeddings[0].clone()
        };

        let embedding_json = serde_json::to_string(&embedding)?;

        // Write to DB
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO chunks (content, source, embedding_json) VALUES (?1, ?2, ?3)",
            params![content, source, embedding_json],
        )?;
        let id = conn.last_insert_rowid();

        // Update in-memory cache
        let mut chunks = self.chunks.write().unwrap();
        chunks.push(RagChunk {
            id,
            content,
            source,
            embedding,
        });

        Ok(())
    }

    /// Search the vector store with hybrid BM25 + semantic scoring.
    /// Runs embedding computation and SQLite queries on a blocking thread
    /// to avoid stalling the tokio runtime.
    pub async fn search(
        self: &Arc<Self>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<crate::evidence::Evidence>, Box<dyn std::error::Error + Send + Sync>> {
        let store = self.clone();
        let query = query.to_string();
        tokio::task::spawn_blocking(move || store.search_blocking(&query, limit))
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?
    }

    fn search_blocking(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<crate::evidence::Evidence>, Box<dyn std::error::Error + Send + Sync>> {
        let _start = Instant::now();

        // 1. Generate query embedding (CPU-intensive)
        let query_embedding = {
            let mut model = self.model.lock().unwrap();
            let embeddings = model.embed(vec![query.to_string()], None)?;
            embeddings[0].clone()
        };

        // 2. Keyword Search (FTS5)
        // Lock ordering rule: always conn -> chunks to avoid deadlocks with insert_chunk.
        let fts_scores: std::collections::HashMap<i64, f64> = {
            let conn = self.conn.lock().unwrap();
            let terms: Vec<String> = query
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .filter(|term| !term.is_empty())
                .map(|term| format!("\"{}\"", term))
                .collect();
            let mut scores = std::collections::HashMap::new();
            if !terms.is_empty() {
                let fts_query = terms.join(" OR ");
                let mut stmt = conn.prepare(
                    "SELECT content_rowid, bm25(chunks_fts) FROM chunks_fts WHERE chunks_fts MATCH ?1 ORDER BY bm25(chunks_fts) LIMIT 50"
                )?;
                let fts_iter = stmt.query_map(params![fts_query], |row| {
                    let id: i64 = row.get(0)?;
                    let score: f64 = row.get(1)?;
                    Ok((id, score))
                });

                if let Ok(iter) = fts_iter {
                    for (id, score) in iter.flatten() {
                        // SQLite BM25 is negative (more negative = better). We invert it.
                        scores.insert(id, score.abs());
                    }
                }
            }
            scores
        };

        // 3. Vector Search (In-Memory Scan)
        // Since we likely have < 50k chunks, a brute-force cosine similarity scan is very fast.
        let chunks = self.chunks.read().unwrap();
        let mut scored_chunks: Vec<(usize, f32)> = chunks
            .iter()
            .enumerate()
            .map(|(idx, chunk)| {
                let score = cosine_similarity(&chunk.embedding, &query_embedding);
                (idx, score)
            })
            .collect();

        // Sort by vector score descending (preliminary top K for vector)
        scored_chunks.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        // 4. Hybrid Scoring & Re-ranking
        let mut results = Vec::new();
        let vector_weight = 0.7;
        let keyword_weight = 0.3;

        // Find max scores for normalization
        let max_vector_score = scored_chunks.first().map(|s| s.1).unwrap_or(1.0).max(0.001);
        let max_keyword_score = fts_scores
            .values()
            .fold(0.0f64, |a, &b| a.max(b))
            .max(0.001);

        // Candidate union: Top 100 from vector + any FTS hits outside Top 100 vector
        for &(idx, v_score) in scored_chunks.iter().take(100).chain(
            scored_chunks
                .iter()
                .skip(100)
                .filter(|&&(idx, _)| fts_scores.contains_key(&chunks[idx].id)),
        ) {
            let chunk = &chunks[idx];
            let normalized_v = v_score.max(0.0) / max_vector_score;
            let k_score = fts_scores.get(&chunk.id).copied().unwrap_or(0.0);
            let normalized_k = k_score / max_keyword_score;

            let final_score =
                (normalized_v * vector_weight) + (normalized_k as f32 * keyword_weight);
            results.push((chunk.clone(), final_score));
        }

        // Sort by final score
        results.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        results.truncate(limit);

        let mut structured_evidence = Vec::new();
        for (chunk, score) in results {
            let evidence_id = format!("rag_{}", chunk.id);
            let ev = crate::evidence::Evidence::new(
                evidence_id,
                "memory".to_string(),
                chunk.source.clone(),
                score,
                format!("RAG chunk from {}", chunk.source),
                chunk.content.clone(),
            );
            structured_evidence.push(ev);
        }

        Ok(structured_evidence)
    }
}

// Helper to calculate cosine similarity
fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    let mut dot_product = 0.0;
    let mut norm_a = 0.0;
    let mut norm_b = 0.0;

    for i in 0..a.len() {
        dot_product += a[i] * b[i];
        norm_a += a[i] * a[i];
        norm_b += b[i] * b[i];
    }

    if norm_a == 0.0 || norm_b == 0.0 {
        return 0.0;
    }

    dot_product / (norm_a.sqrt() * norm_b.sqrt())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_rag_hybrid_search() {
        let _ = std::fs::remove_file(".rusty_claw_memory.db");
        let store = Arc::new(VectorStore::new().expect("Failed to init"));

        store
            .insert_chunk("Rust is fast.".to_string(), "doc1".to_string())
            .await
            .unwrap();
        store
            .insert_chunk("Python is easy.".to_string(), "doc2".to_string())
            .await
            .unwrap();
        store
            .insert_chunk("The rusty claw grabs.".to_string(), "doc3".to_string())
            .await
            .unwrap();

        // 1. Vector match (semantic)
        let res = store.search("speed performance", 1).await.unwrap();
        assert_eq!(res[0].source_path, "doc1");

        // 2. Keyword match (exact)
        let res2 = store.search("rusty claw", 1).await.unwrap();
        assert_eq!(res2[0].source_path, "doc3");
    }
}
