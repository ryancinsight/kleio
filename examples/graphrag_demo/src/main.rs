use kleio::core::graph::{GraphData, GraphFactory, GraphStore, Relationship};
use kleio::core::rag::graphrag::GraphRAGEngineImpl;
use kleio::core::rag::{Document, GraphRAGConfig, GraphRAGContext, GraphRAGEngine, TfIdfEmbedder};
use kleio::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("Kleio GraphRAG demo");
    demonstrate_retrieval_and_graph().await?;

    // Step 6: Demonstrate comprehensive graph store capabilities
    println!("\n🔗 Demonstrating comprehensive graph store capabilities...");
    let mut graph = GraphFactory::create_memory_graph()?;

    println!("  🏗️  Factory now returns Box<dyn GraphStore> with full capabilities:");
    println!("     • GraphOperations: CRUD operations (add/get/remove nodes/edges)");

    // Add nodes
    let node1_data = GraphData::new("Person".to_string())
        .with_property("name".to_string(), Value::Text("Charlie".to_string()))
        .with_property("age".to_string(), Value::Integer(30));
    let node1_id = graph.add_node(node1_data)?;

    let node2_data = GraphData::new("Person".to_string())
        .with_property("name".to_string(), Value::Text("Diana".to_string()))
        .with_property("age".to_string(), Value::Integer(28));
    let node2_id = graph.add_node(node2_data)?;

    // Add relationship
    let friendship = Relationship::bidirectional("FRIENDS".to_string());
    let edge_id = graph.add_edge(node1_id, node2_id, friendship, None)?;

    println!("Added nodes: {} and {}", node1_id, node2_id);
    println!("Added edge: {}", edge_id);

    // Test GraphOperations capabilities
    let neighbors =
        graph.get_neighbors(node1_id, kleio::core::graph::traversal::TraversalDirection::Both)?;
    println!("  ✅ GraphOperations - Charlie's neighbors: {:?}", neighbors);

    // Test GraphQuery capabilities (now accessible!)
    println!("     • GraphQuery: Advanced querying (find_shortest_path, traverse, etc.)");
    let path = graph.find_shortest_path(node1_id, node2_id)?;
    println!("  ✅ GraphQuery - Shortest path from Charlie to Diana: {:?}", path);

    let traversal =
        graph.traverse(node1_id, kleio::core::graph::TraversalStrategy::BreadthFirst, Some(2))?;
    println!("  ✅ GraphQuery - BFS traversal from Charlie (max depth 2): {:?}", traversal);

    // Test GraphTransaction capabilities (now accessible!)
    println!("     • GraphTransaction: Transaction management (begin/commit/rollback)");
    graph.begin_transaction()?;

    let temp_node_data = GraphData::new("Person".to_string())
        .with_property("name".to_string(), Value::Text("Eve".to_string()));
    let temp_node_id = graph.add_node(temp_node_data)?;
    println!("  ✅ GraphTransaction - Added node {} in transaction", temp_node_id);

    graph.commit_transaction()?;
    println!("  ✅ GraphTransaction - Transaction committed successfully");

    // Verify the committed node exists
    let eve_node = graph.get_node(temp_node_id)?;
    println!("  ✅ Verification - Eve node exists after commit: {}", eve_node.is_some());

    // Demonstrate clustering coefficient calculation with a known graph
    println!("\nDemonstrating clustering coefficient calculation");
    demonstrate_clustering_coefficient().await?;

    println!("Graph operations completed successfully!");

    // Step 8: Demonstrate comprehensive persistent graph storage
    println!("\n💾 Demonstrating comprehensive persistent graph storage...");
    demonstrate_comprehensive_persistence().await?;

    println!("\n✅ GraphRAG demo completed successfully!");
    println!("\nKey features demonstrated:");
    println!("  ✓ Explicit document nodes and relationships");
    println!("  ✓ Entity metadata and relationship management");
    println!("  ✓ Similarity retrieval and separate reasoning node paths");
    println!("  ✓ Comprehensive GraphStore capabilities (Operations + Query + Transaction)");
    println!("  - Clustering coefficients checked against known graph values");
    println!("  - Persistent graph auto-flush and close/reopen round trips");

    Ok(())
}

fn create_sample_documents() -> Vec<Document> {
    vec![
        Document {
            id: "doc1".to_string(),
            content: "Alice is a software engineer at TechCorp. She specializes in database systems and works closely with the data science team.".to_string(),
            embedding: None,
            metadata: Some({
                let mut meta = HashMap::new();
                meta.insert("source".to_string(), kleio::core::common::types::Value::Text("hr_system".to_string()));
                meta.insert("department".to_string(), kleio::core::common::types::Value::Text("engineering".to_string()));
                meta
            }),
        },
        Document {
            id: "doc2".to_string(),
            content: "Bob is a data scientist who joined TechCorp last year. He works on machine learning models and collaborates with Alice on database optimization.".to_string(),
            embedding: None,
            metadata: Some({
                let mut meta = HashMap::new();
                meta.insert("source".to_string(), kleio::core::common::types::Value::Text("hr_system".to_string()));
                meta.insert("department".to_string(), kleio::core::common::types::Value::Text("data_science".to_string()));
                meta
            }),
        },
        Document {
            id: "doc3".to_string(),
            content: "TechCorp is a leading technology company focused on database solutions and artificial intelligence. The company has a strong engineering culture.".to_string(),
            embedding: None,
            metadata: Some({
                let mut meta = HashMap::new();
                meta.insert("source".to_string(), kleio::core::common::types::Value::Text("company_info".to_string()));
                meta.insert("type".to_string(), kleio::core::common::types::Value::Text("organization".to_string()));
                meta
            }),
        },
    ]
}

// This adapter uses the supported document API. Entity attributes are metadata;
// similarity retrieval and graph reasoning are separate capabilities today.
async fn demonstrate_retrieval_and_graph() -> Result<(), Box<dyn std::error::Error>> {
    let mut documents = create_sample_documents();
    for (name, kind, detail) in [
        ("Alice", "PERSON", "Software Engineer"),
        ("Bob", "PERSON", "Data Scientist"),
        ("TechCorp", "ORGANIZATION", "Technology Company"),
    ] {
        let metadata = HashMap::from([
            ("name".to_string(), Value::Text(name.to_string())),
            ("entity_type".to_string(), Value::Text(kind.to_string())),
            ("description".to_string(), Value::Text(detail.to_string())),
        ]);
        documents.push(
            Document::new(name.to_string(), format!("{name} {detail}")).with_metadata(metadata),
        );
    }

    let graph_store: Arc<Mutex<Box<dyn GraphStore>>> =
        Arc::new(Mutex::new(GraphFactory::create_memory_graph()?));
    let embedder = Arc::new(TfIdfEmbedder::new(&documents));
    let mut engine =
        GraphRAGEngineImpl::new(Arc::clone(&graph_store), embedder, GraphRAGConfig::default());
    let mut entity_ids = HashMap::new();
    for document in &documents {
        let id = engine.add_document(document).await?;
        entity_ids.insert(document.id.as_str(), id);
    }
    let alice = entity_ids["Alice"];
    let bob = entity_ids["Bob"];
    let company = entity_ids["TechCorp"];
    engine.add_relationship(alice, company, "WORKS_AT", 0.9).await?;
    engine.add_relationship(alice, bob, "COLLEAGUE", 0.8).await?;

    let mut neighbors = graph_store
        .lock()
        .map_err(|_| std::io::Error::other("graph store lock poisoned"))?
        .get_neighbors(alice, kleio::core::graph::traversal::TraversalDirection::Outgoing)?;
    neighbors.sort_unstable();
    let mut expected = vec![bob, company];
    expected.sort_unstable();
    assert_eq!(neighbors, expected);
    println!("Related graph node IDs: {neighbors:?}");

    let path = engine.get_reasoning_paths(alice, bob, 2).await?;
    assert!(path.iter().any(|path| path.nodes == [alice, bob]));
    // The current engine's scored edge metadata needs separate qualification.
    println!("Reasoning node paths: {:?}", path.iter().map(|p| &p.nodes).collect::<Vec<_>>());

    let context = GraphRAGContext {
        query: "Alice Software Engineer".to_string(),
        max_results: 3,
        similarity_threshold: 0.1,
        max_depth: 2,
        parameters: HashMap::new(),
    };
    let result = engine.query(&context).await?;
    assert!(!result.documents.is_empty());
    assert_eq!(result.documents[0].id, alice);
    assert_eq!(result.documents.len(), result.scores.len());
    println!("Similarity results: {}", result.documents.len());
    println!("Graph-enhanced query reasoning is not implemented in this engine; separate paths are shown above.");
    Ok(())
}

async fn demonstrate_clustering_coefficient() -> Result<(), Box<dyn std::error::Error>> {
    use kleio::core::graph::algorithms::GraphMetrics;
    use kleio::core::graph::storage::InMemoryGraphStore;
    use kleio::core::graph::GraphOperations;

    println!("  🔧 Creating test graph with known clustering properties...");

    let mut graph = InMemoryGraphStore::new();

    // Create a more interesting graph structure for clustering coefficient demo
    // Triangle: nodes 1-2-3-1 (perfect clustering)
    let node1_data = GraphData::new("person".to_string())
        .with_property("name".to_string(), Value::Text("Alice".to_string()));
    let node2_data = GraphData::new("person".to_string())
        .with_property("name".to_string(), Value::Text("Bob".to_string()));
    let node3_data = GraphData::new("person".to_string())
        .with_property("name".to_string(), Value::Text("Charlie".to_string()));

    let node1 = graph.add_node(node1_data)?;
    let node2 = graph.add_node(node2_data)?;
    let node3 = graph.add_node(node3_data)?;

    // Create triangle (perfect clustering)
    let friendship = Relationship::new("FRIENDS".to_string());
    graph.add_edge(node1, node2, friendship.clone(), None)?;
    graph.add_edge(node2, node3, friendship.clone(), None)?;
    graph.add_edge(node3, node1, friendship.clone(), None)?;

    // Add a few more nodes for star pattern (zero clustering)
    let node4_data = GraphData::new("person".to_string())
        .with_property("name".to_string(), Value::Text("Diana".to_string()));
    let node5_data = GraphData::new("person".to_string())
        .with_property("name".to_string(), Value::Text("Eve".to_string()));

    let node4 = graph.add_node(node4_data)?;
    let node5 = graph.add_node(node5_data)?;

    // Connect node1 to additional nodes (creating star pattern from node1)
    graph.add_edge(node1, node4, friendship.clone(), None)?;
    graph.add_edge(node1, node5, friendship.clone(), None)?;

    println!("  Computing clustering coefficients for the known graph");

    // Define get_neighbors function for the algorithm
    let get_neighbors = |node_id: kleio::core::graph::NodeId| -> Result<
        Vec<kleio::core::graph::NodeId>,
        kleio::core::common::error::OxidbError,
    > {
        graph.get_neighbors(node_id, kleio::core::graph::traversal::TraversalDirection::Both)
    };

    // Calculate clustering coefficients
    let clustering1 = GraphMetrics::clustering_coefficient(node1, get_neighbors)?;
    let clustering2 = GraphMetrics::clustering_coefficient(node2, get_neighbors)?;
    let clustering3 = GraphMetrics::clustering_coefficient(node3, get_neighbors)?;
    let clustering4 = GraphMetrics::clustering_coefficient(node4, get_neighbors)?;
    let clustering5 = GraphMetrics::clustering_coefficient(node5, get_neighbors)?;

    println!("  📊 Clustering coefficient results:");
    println!(
        "    • Alice (node {}): {:.3} (central hub with mixed connections)",
        node1, clustering1
    );
    println!("    • Bob (node {}): {:.3} (part of triangle)", node2, clustering2);
    println!("    • Charlie (node {}): {:.3} (part of triangle)", node3, clustering3);
    println!("    • Diana (node {}): {:.3} (leaf node)", node4, clustering4);
    println!("    • Eve (node {}): {:.3} (leaf node)", node5, clustering5);

    // Calculate average clustering coefficient
    let all_nodes = vec![node1, node2, node3, node4, node5];
    let avg_clustering = GraphMetrics::average_clustering_coefficient(&all_nodes, get_neighbors)?;
    for (actual, expected) in [
        (clustering1, 1.0 / 6.0),
        (clustering2, 1.0),
        (clustering3, 1.0),
        (clustering4, 0.0),
        (clustering5, 0.0),
        (avg_clustering, 13.0 / 30.0),
    ] {
        assert!((actual - expected).abs() < 1e-12);
    }
    println!("    • Average clustering coefficient: {:.3}", avg_clustering);

    Ok(())
}

async fn demonstrate_comprehensive_persistence() -> Result<(), Box<dyn std::error::Error>> {
    use kleio::core::graph::storage::PersistentGraphStore;
    use kleio::core::graph::{GraphFactory, GraphOperations};

    let temp_dir = tempfile::tempdir()?;
    let storage_path = temp_dir.path().join("demo_comprehensive_graph.db");

    println!(
        "  📁 Creating persistent graph store with FULL GraphStore capabilities at: {:?}",
        storage_path
    );
    println!("     🏗️  Factory returns Box<dyn GraphStore> - NOT just GraphOperations!");

    // Verify the configured auto-flush threshold on disposable storage.
    let auto_path = temp_dir.path().join("auto_flush.db");
    let mut auto_store = PersistentGraphStore::with_auto_flush(&auto_path, 3)?;
    let first = auto_store.add_node(GraphData::new("fixture".into()))?;
    let second = auto_store.add_node(GraphData::new("fixture".into()))?;
    assert!(auto_store.is_dirty());
    assert!(!auto_path.exists());
    let third = auto_store.add_node(GraphData::new("fixture".into()))?;
    assert!(!auto_store.is_dirty());
    assert!(auto_path.is_file());
    drop(auto_store);
    let auto_reopened = GraphFactory::create_persistent_graph(&auto_path)?;
    for id in [first, second, third] {
        assert!(auto_reopened.get_node(id)?.is_some());
    }
    drop(auto_reopened);
    println!("  Auto-flush threshold and reopen verified (3 operations)");

    // But also demonstrate that the factory method gives us full capabilities
    let mut factory_store = GraphFactory::create_persistent_graph(&storage_path)?;

    println!("  ➕ Testing comprehensive capabilities on factory-created persistent store...");

    // Test GraphOperations
    let node1_data = GraphData::new("company".to_string())
        .with_property("name".to_string(), Value::Text("Kleio Corp".to_string()))
        .with_property("founded".to_string(), Value::Integer(2024));

    let node2_data = GraphData::new("product".to_string())
        .with_property("name".to_string(), Value::Text("Kleio Database".to_string()))
        .with_property("version".to_string(), Value::Text("1.0".to_string()));

    let node3_data = GraphData::new("feature".to_string())
        .with_property("name".to_string(), Value::Text("GraphRAG".to_string()));

    let node1_id = factory_store.add_node(node1_data)?;
    let node2_id = factory_store.add_node(node2_data)?;
    let node3_id = factory_store.add_node(node3_data)?;

    // Add relationships
    let develops_rel = Relationship::new("DEVELOPS".to_string());
    let includes_rel = Relationship::new("INCLUDES".to_string());
    factory_store.add_edge(node1_id, node2_id, develops_rel, None)?;
    factory_store.add_edge(node2_id, node3_id, includes_rel, None)?;

    println!("  ✅ GraphOperations - Added {} nodes and 2 edges", 3);

    // Test GraphQuery capabilities (NOW ACCESSIBLE via factory!)
    println!("  🔍 Testing GraphQuery capabilities (previously inaccessible)...");

    let database_nodes =
        factory_store.find_nodes_by_property("name", &Value::Text("Kleio Database".to_string()))?;
    println!(
        "    ✅ find_nodes_by_property: Found {} nodes with name 'Kleio Database'",
        database_nodes.len()
    );

    let path = factory_store.find_shortest_path(node1_id, node3_id)?;
    println!("    ✅ find_shortest_path: Path from company to feature: {:?}", path);

    let traversal = factory_store.traverse(
        node1_id,
        kleio::core::graph::TraversalStrategy::BreadthFirst,
        Some(2),
    )?;
    println!("    ✅ traverse: BFS traversal from company (depth 2): {} nodes", traversal.len());

    // Test GraphTransaction capabilities (NOW ACCESSIBLE via factory!)
    println!("  💼 Testing GraphTransaction capabilities (previously inaccessible)...");

    factory_store.begin_transaction()?;
    println!("    🔄 Transaction started");

    let user_data = GraphData::new("user".to_string())
        .with_property("name".to_string(), Value::Text("Demo User".to_string()));
    let user_id = factory_store.add_node(user_data)?;

    let uses_rel = Relationship::new("USES".to_string());
    factory_store.add_edge(user_id, node2_id, uses_rel, None)?;

    println!("    ✨ Added user node and relationship in transaction");

    factory_store.commit_transaction()?;
    println!("    ✅ Transaction committed successfully");

    // Verify the transaction worked
    let user_node = factory_store.get_node(user_id)?;
    println!("    ✅ Verification: User node exists after commit: {}", user_node.is_some());

    // Show the power of having all capabilities together
    println!("  🚀 Demonstrating combined capabilities...");

    // Find all nodes connected to the database
    let db_neighbors = factory_store
        .get_neighbors(node2_id, kleio::core::graph::traversal::TraversalDirection::Both)?;
    println!("    📊 Database has {} connections", db_neighbors.len());

    // The graph API supports property queries; property updates are not exposed.
    let company_nodes =
        factory_store.find_nodes_by_property("name", &Value::Text("Kleio Corp".to_string()))?;
    assert_eq!(company_nodes, vec![node1_id]);
    println!("    Company property lookup verified (no update operation)");

    println!("  🧹 Cleaning up demo files...");
    drop(factory_store);
    let reopened = GraphFactory::create_persistent_graph(&storage_path)?;
    assert!(reopened.get_node(user_id)?.is_some());
    drop(reopened);

    Ok(())
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn supported_document_query_and_graph_path() {
        super::demonstrate_retrieval_and_graph().await.unwrap();
    }

    #[tokio::test]
    async fn persistent_example_uses_disposable_storage() {
        super::demonstrate_comprehensive_persistence().await.unwrap();
    }
}
