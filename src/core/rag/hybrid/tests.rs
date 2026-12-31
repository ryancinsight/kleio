use super::*;
use crate::core::rag::embedder::SemanticEmbedder;
use crate::core::rag::graphrag::GraphRAGEngineImpl;
use crate::core::rag::retriever::InMemoryRetriever;
use std::sync::{Arc, Mutex};

#[test]
fn test_hybrid_config() {
    moirai_executor::block_on(async {
        let config = HybridRAGConfig::default();
        assert_eq!(config.vector_weight, 0.5);
        assert_eq!(config.graph_weight, 0.5);
        assert_eq!(config.max_vector_results, 20);
    });
}

#[test]
fn test_hybrid_score_calculation() {
    moirai_executor::block_on(async {
        let vector_retriever = Arc::new(InMemoryRetriever::new(Vec::new()));
        let graph_store = crate::core::graph::InMemoryGraphStore::new();
        let embedder = Arc::new(SemanticEmbedder::new(128));
        let config = crate::core::rag::graphrag::GraphRAGConfig::default();
        let graph_engine = Arc::new(GraphRAGEngineImpl::new(
            Arc::new(Mutex::new(Box::new(graph_store))),
            embedder.clone(),
            config,
        ));

        let engine = HybridRAGEngine::new(
            vector_retriever,
            graph_engine,
            embedder,
            HybridRAGConfig::default(),
        );

        let score = engine.calculate_hybrid_score(Some(0.8), Some(0.6));
        assert_eq!(score, 0.8 * 0.5 + 0.6 * 0.5); // 0.4 + 0.3 = 0.7
    });
}

#[test]
fn test_builder() {
    moirai_executor::block_on(async {
        let vector_retriever = Arc::new(InMemoryRetriever::new(Vec::new()));
        let graph_store = crate::core::graph::InMemoryGraphStore::new();
        let embedder = Arc::new(SemanticEmbedder::new(128));
        let config = crate::core::rag::graphrag::GraphRAGConfig::default();
        let graph_engine = Arc::new(GraphRAGEngineImpl::new(
            Arc::new(Mutex::new(Box::new(graph_store))),
            embedder.clone(),
            config,
        ));

        let engine = HybridRAGEngineBuilder::new()
            .with_vector_retriever(vector_retriever)
            .with_graph_engine(graph_engine)
            .with_embedding_model(embedder)
            .with_vector_weight(0.7)
            .build()
            .unwrap();

        assert_eq!(engine.config().vector_weight, 0.7);
        assert_eq!(engine.config().graph_weight, 0.3);
    });
}

#[test]
fn test_combine_results_nan_sorting() {
    moirai_executor::block_on(async {
        let vector_retriever = Arc::new(InMemoryRetriever::new(Vec::new()));
        let graph_store = crate::core::graph::InMemoryGraphStore::new();
        let embedder = Arc::new(SemanticEmbedder::new(4));
        let graph_engine = Arc::new(GraphRAGEngineImpl::new(
            Arc::new(Mutex::new(Box::new(graph_store))),
            embedder.clone(),
            crate::core::rag::graphrag::GraphRAGConfig::default(),
        ));

        let engine = HybridRAGEngine::new(
            vector_retriever,
            graph_engine,
            embedder,
            HybridRAGConfig { enable_vector_filtering: false, ..HybridRAGConfig::default() },
        );

        let make_node = |id: u64| KnowledgeNode {
            id,
            node_type: "doc".to_string(),
            content: format!("node_{id}"),
            metadata: HashMap::new(),
            embedding: None,
        };

        let graph_result = GraphRAGResult {
            documents: vec![make_node(1), make_node(2), make_node(3), make_node(4)],
            reasoning_paths: Vec::new(),
            scores: vec![f64::NAN, 0.2, -f64::NAN, 0.9],
            metadata: HashMap::new(),
        };

        let results =
            engine.combine_results(Vec::new(), graph_result, &[1.0, 0.0, 0.0, 0.0]).await.unwrap();
        let ids: Vec<&str> = results.iter().map(|r| r.document.id.as_str()).collect();

        // Finite scores descend first, and both +NaN and -NaN sink to the end
        assert_eq!(&ids[..2], &["4", "2"]);
        assert!(results[0].hybrid_score > results[1].hybrid_score);
        assert!(results[2].hybrid_score.is_nan());
        assert!(results[3].hybrid_score.is_nan());
        assert!(ids[2..].contains(&"1"));
        assert!(ids[2..].contains(&"3"));
    });
}
