use std::path::PathBuf;

use crate::core::indexing::blink_tree::error::BlinkTreeError;
use crate::core::indexing::blink_tree::node::{BlinkTreeNode, KeyType, PageId, PrimaryKey};
use crate::core::indexing::blink_tree::page_io::{BlinkPageManager, SENTINEL_PAGE_ID};

mod delete;
mod insert;
mod search;

pub use delete::*;

/// Blink Tree Index implementation with concurrent access support
///
/// Key features:
/// - Lock-free reads during splits using right-link pointers
/// - High keys for safe concurrent traversal
/// - Minimal locking for write operations
#[derive(Debug)]
pub struct BlinkTreeIndex {
    pub name: String,
    pub path: PathBuf,
    pub order: usize,
    pub(super) root_page_id: PageId,
    pub(super) page_manager: BlinkPageManager,
}

impl BlinkTreeIndex {
    /// Create a new Blink tree index
    pub fn new(name: String, path: PathBuf, order: usize) -> Result<Self, BlinkTreeError> {
        if order < 3 {
            return Err(BlinkTreeError::Generic(
                "Order must be at least 3 for a valid Blink tree".to_string(),
            ));
        }

        let page_manager = BlinkPageManager::new(&path, order, true)?;
        let root_page_id = page_manager.get_root_page_id();

        let mut tree = Self { name, path, order, root_page_id, page_manager };

        // If this is a new tree (no root), create the initial root leaf node
        if tree.root_page_id == SENTINEL_PAGE_ID {
            tree.create_initial_root()?;
        }

        Ok(tree)
    }

    /// Create the initial root node (leaf node)
    fn create_initial_root(&mut self) -> Result<(), BlinkTreeError> {
        let new_page_id = self.allocate_new_page_id()?;

        let root_node = BlinkTreeNode::Leaf {
            page_id: new_page_id,
            parent_page_id: None,
            keys: Vec::new(),
            values: Vec::new(),
            right_link: None, // No right sibling initially
            high_key: None,   // No high key for root
        };

        self.write_node(&root_node)?;
        self.root_page_id = new_page_id;
        self.page_manager.set_root_page_id(new_page_id)?;

        Ok(())
    }

    /// Lock-free search for primary keys (NEW for Blink tree)
    /// This is the core concurrent access feature - readers can traverse
    /// the tree without locks even during splits
    pub fn find_primary_keys(
        &self,
        key: &KeyType,
    ) -> Result<Option<Vec<PrimaryKey>>, BlinkTreeError> {
        if self.root_page_id == SENTINEL_PAGE_ID {
            return Ok(None);
        }

        // Start from root and traverse down with cycle detection.
        let mut current_page_id = self.root_page_id;
        let mut visited = std::collections::HashSet::new();

        loop {
            Self::visit_page(&mut visited, current_page_id)?;
            let current_node = self.read_node(current_page_id)?;

            if current_node.is_leaf() {
                // We've reached a leaf node - search for the key
                return self.search_leaf_node(current_node, key, &mut visited);
            }
            // Internal node - find next level to search
            current_page_id = self.find_next_page_in_internal(current_node, key, &mut visited)?;
        }
    }

    /// Search within a leaf node for a specific key
    fn search_leaf_node(
        &self,
        mut leaf_node: BlinkTreeNode,
        search_key: &KeyType,
        visited: &mut std::collections::HashSet<PageId>,
    ) -> Result<Option<Vec<PrimaryKey>>, BlinkTreeError> {
        loop {
            match leaf_node {
                BlinkTreeNode::Leaf { ref keys, ref values, right_link, .. } => {
                    // First check if this node is safe for our search key
                    if !leaf_node.is_safe_for_key(search_key) {
                        // Key might be in right sibling due to concurrent split
                        if let Some(right_page_id) = right_link {
                            Self::visit_page(visited, right_page_id)?;
                            leaf_node = self.read_node(right_page_id)?;
                            continue;
                        }
                        // No right sibling, key definitely not found
                        return Ok(None);
                    }

                    // Search within this node
                    for (i, key) in keys.iter().enumerate() {
                        if key == search_key {
                            let entry = values.get(i).ok_or_else(|| {
                                BlinkTreeError::Generic(format!(
                                    "Malformed leaf node: missing value at index {i}"
                                ))
                            })?;
                            return Ok(Some(entry.to_primary_keys()));
                        }
                    }

                    return Ok(None);
                }
                _ => return Err(BlinkTreeError::UnexpectedNodeType),
            }
        }
    }

    /// Find the next page to search in an internal node (with right-link following)
    fn find_next_page_in_internal(
        &self,
        mut internal_node: BlinkTreeNode,
        search_key: &KeyType,
        visited: &mut std::collections::HashSet<PageId>,
    ) -> Result<PageId, BlinkTreeError> {
        loop {
            match internal_node {
                BlinkTreeNode::Internal { ref children, right_link, .. } => {
                    // Check if this node is safe for our search key
                    if !internal_node.is_safe_for_key(search_key) {
                        // Key might be in right sibling due to concurrent split
                        if let Some(right_page_id) = right_link {
                            Self::visit_page(visited, right_page_id)?;
                            internal_node = self.read_node(right_page_id)?;
                            continue;
                        }
                        // No right sibling, follow rightmost child
                        return children.last().copied().ok_or_else(|| {
                            BlinkTreeError::Generic(
                                "Malformed internal node: children list is empty".to_string(),
                            )
                        });
                    }

                    // Find appropriate child to follow
                    let child_index = internal_node.find_child_index(search_key)?;
                    return children.get(child_index).copied().ok_or_else(|| {
                        BlinkTreeError::Generic(format!(
                            "Malformed internal node: missing child at index {child_index}"
                        ))
                    });
                }
                _ => return Err(BlinkTreeError::UnexpectedNodeType),
            }
        }
    }

    pub(super) fn visit_page(
        visited: &mut std::collections::HashSet<PageId>,
        page_id: PageId,
    ) -> Result<(), BlinkTreeError> {
        if !visited.insert(page_id) {
            return Err(BlinkTreeError::TreeLogicError(format!(
                "Cycle detected in B-link tree at page {page_id}"
            )));
        }
        Ok(())
    }

    /// Helper methods for page management
    pub(super) fn allocate_new_page_id(&mut self) -> Result<PageId, BlinkTreeError> {
        self.page_manager.allocate_new_page_id()
    }

    pub(super) fn deallocate_page_id(&mut self, page_id: PageId) -> Result<(), BlinkTreeError> {
        self.page_manager.deallocate_page_id(page_id)
    }

    pub(super) fn read_node(&self, page_id: PageId) -> Result<BlinkTreeNode, BlinkTreeError> {
        self.page_manager.read_node(page_id)
    }

    pub(super) fn write_node(&mut self, node: &BlinkTreeNode) -> Result<(), BlinkTreeError> {
        self.page_manager.write_node(node)
    }

    /// Write metadata if root has changed
    pub(super) fn write_metadata_if_root_changed(
        &mut self,
        old_root_id: PageId,
    ) -> Result<(), BlinkTreeError> {
        if self.root_page_id != old_root_id {
            self.page_manager.set_root_page_id(self.root_page_id)
        } else {
            Ok(())
        }
    }

    /// Get the order of this tree
    pub const fn get_order(&self) -> usize {
        self.order
    }

    /// Get the current root page ID
    pub const fn get_root_page_id(&self) -> PageId {
        self.root_page_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn k(s: &str) -> KeyType {
        s.as_bytes().to_vec()
    }

    fn setup_tree(test_name: &str) -> (BlinkTreeIndex, PathBuf, TempDir) {
        let temp_dir = TempDir::new().unwrap();
        let tree_path = temp_dir.path().join(format!("{}.blink", test_name));
        let tree = BlinkTreeIndex::new("test_blink".to_string(), tree_path.clone(), 5).unwrap();
        (tree, tree_path, temp_dir)
    }

    #[test]
    fn test_new_blink_tree_creation() {
        let (tree, _path, _temp_dir) = setup_tree("test_new_creation");

        assert_eq!(tree.name, "test_blink");
        assert_eq!(tree.order, 5);
        assert_ne!(tree.root_page_id, SENTINEL_PAGE_ID);

        // Root should be a leaf node initially
        let root_node = tree.read_node(tree.root_page_id).unwrap();
        assert!(root_node.is_leaf());
        assert_eq!(root_node.get_keys().len(), 0);
    }

    #[test]
    fn test_search_empty_tree() {
        let (tree, _path, _temp_dir) = setup_tree("test_search_empty");

        let result = tree.find_primary_keys(&k("nonexistent")).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_concurrent_safety_methods() {
        let (tree, _path, _temp_dir) = setup_tree("test_concurrent_safety");

        // Test that search works on empty tree
        assert!(tree.find_primary_keys(&k("test")).unwrap().is_none());

        // Test node safety checking
        let root_node = tree.read_node(tree.root_page_id).unwrap();
        assert!(root_node.is_safe_for_key(&k("any_key"))); // Should be safe since no high key
    }

    #[test]
    fn issue_141_insert_into_leaf_follows_right_link_and_dedups_insert_key_value() {
        let (_tree, _path, temp_dir) = setup_tree("test_insert_right_link");
        // Populate enough keys in an order-3 tree to create multiple leaves with high keys.
        let mut small_path = temp_dir.path().join("small.blink");
        small_path.set_extension("blink");
        let mut small = BlinkTreeIndex::new("s".to_string(), small_path, 3).unwrap();
        for key in ["a", "b", "c", "d", "e", "f", "g", "h", "i"] {
            small.insert(k(key), format!("pk_{key}").into_bytes()).unwrap();
        }
        // Start from the leftmost leaf and hand insert_into_leaf a key belonging in a far-right leaf.
        let left_leaf = small.find_leftmost_leaf_for_key(&k("a")).unwrap();
        let stale_path = vec![small.root_page_id, left_leaf];
        small.insert_into_leaf(left_leaf, k("z"), b"pk_z".to_vec(), stale_path).unwrap();
        assert_eq!(small.find_primary_keys(&k("z")).unwrap(), Some(vec![b"pk_z".to_vec()]));
        assert!(small.verify_structure().is_ok());
        // Trigger a split via the stale left leaf too.
        for key in ["z1", "z2", "z3"] {
            let stale_path = vec![small.root_page_id, left_leaf];
            small
                .insert_into_leaf(left_leaf, k(key), format!("pk_{key}").into_bytes(), stale_path)
                .unwrap();
        }
        assert!(small.verify_structure().is_ok());
        for key in ["a", "b", "c", "d", "e", "f", "g", "h", "i", "z", "z1", "z2", "z3"] {
            assert!(small.find_primary_keys(&k(key)).unwrap().is_some(), "missing {key}");
        }
        // Ensure BlinkTreeNode::insert_key_value deduplicates PKs.
        let mut leaf = BlinkTreeNode::Leaf {
            page_id: 1,
            parent_page_id: None,
            keys: vec![k("k")],
            values: vec![vec![b"pk1".to_vec()].into()],
            right_link: None,
            high_key: None,
        };
        leaf.insert_key_value(
            k("k"),
            crate::core::indexing::blink_tree::node::InsertValue::PrimaryKeys(vec![
                b"pk1".to_vec(),
                b"pk2".to_vec(),
                b"pk2".to_vec(),
            ]),
            4,
        )
        .unwrap();
        leaf.insert_key_value(
            k("fresh"),
            crate::core::indexing::blink_tree::node::InsertValue::PrimaryKeys(vec![
                b"pk9".to_vec(),
                b"pk9".to_vec(),
                b"pk8".to_vec(),
            ]),
            4,
        )
        .unwrap();
        if let BlinkTreeNode::Leaf { values, .. } = leaf {
            assert_eq!(values[0].to_primary_keys(), vec![b"pk9".to_vec(), b"pk8".to_vec()]);
            assert_eq!(values[1].to_primary_keys(), vec![b"pk1".to_vec(), b"pk2".to_vec()]);
        } else {
            panic!("expected leaf");
        }
    }
}
