//! The sidebar's folder tree: built from the folder list, with sorting, subtree counts,
//! node keys, expansion state and ancestor keys.

use std::collections::{HashMap, HashSet};

use qicasa_core::db::FolderRow;

use crate::order::compare_segments;

/// One folder in a root's tree. `folder_id` is `None` for an intermediate
/// directory that holds no folder row of its own (a "virtual" node).
pub struct Node {
    pub segment: String,
    pub abs_path: String,
    pub folder_id: Option<i64>,
    /// Photos directly in this folder (`file_count`); 0 for a virtual node.
    pub file_count: i64,
    pub children: Vec<usize>,
    /// `file_count` summed over this node and everything below it.
    pub subtree_count: i64,
}

/// One root's nodes in an arena. `top` holds the indices of the root's direct children.
#[derive(Default)]
pub struct RootTree {
    pub nodes: Vec<Node>,
    pub top: Vec<usize>,
}

/// Build the tree for the folders of one root. `folders` must all belong to it.
pub fn build_tree(folders: &[&FolderRow], root_path: &str) -> RootTree {
    let root = qicasa_core::pathkey::trim_key(root_path);
    let mut nodes: Vec<Node> = Vec::new();
    let mut top: Vec<usize> = Vec::new();
    // (parent index or usize::MAX for the root, segment) -> node index
    let mut seen: HashMap<(usize, String), usize> = HashMap::new();

    for folder in folders {
        let rel = if let Some(rest) = qicasa_core::pathkey::strip_root(&folder.path, root) {
            rest
        } else {
            // Not under the root (should not happen): use the whole path as segments.
            folder.path.as_str()
        };
        if rel.is_empty() {
            // The root directory itself holds photos; it has no node, only the header.
            continue;
        }
        let mut parent = usize::MAX;
        let mut abs = root.to_owned();
        for seg in rel.split('/') {
            abs = qicasa_core::pathkey::join_key(&abs, seg);
            let next = nodes.len();
            let idx = *seen.entry((parent, seg.to_owned())).or_insert_with(|| {
                nodes.push(Node { segment: seg.to_owned(), abs_path: abs.clone(), folder_id: None, file_count: 0, children: Vec::new(), subtree_count: 0 });
                if parent == usize::MAX {
                    top.push(next);
                } else {
                    nodes[parent].children.push(next);
                }
                next
            });
            parent = idx;
        }
        nodes[parent].folder_id = Some(folder.id);
        nodes[parent].file_count = folder.file_count;
    }

    sort_nodes(&nodes, &mut top);
    for i in 0..nodes.len() {
        let mut kids = std::mem::take(&mut nodes[i].children);
        sort_nodes(&nodes, &mut kids);
        nodes[i].children = kids;
    }
    for &t in &top.clone() {
        subtree(&mut nodes, t);
    }
    RootTree { nodes, top }
}

fn sort_nodes(nodes: &[Node], ids: &mut [usize]) {
    ids.sort_by(|&a, &b| compare_segments(&nodes[a].segment, &nodes[b].segment));
}

fn subtree(nodes: &mut [Node], i: usize) -> i64 {
    let mut total = nodes[i].file_count;
    for c in nodes[i].children.clone() {
        total += subtree(nodes, c);
    }
    nodes[i].subtree_count = total;
    total
}

/// Stable key for expansion tracking: "node:<folder id>" or "vnode:<root>:<depth>:<segment>".
pub fn node_key(root_id: i64, node: &Node, depth: usize) -> String {
    match node.folder_id {
        Some(id) => format!("node:{id}"),
        None => format!("vnode:{root_id}:{depth}:{}", node.segment),
    }
}

/// Depth 0 is open unless "c:<key>" is present; deeper nodes are closed unless "<key>" is present.
pub fn is_expanded(key: &str, depth: usize, expanded: &HashSet<String>) -> bool {
    if depth == 0 {
        !expanded.contains(&format!("c:{key}"))
    } else {
        expanded.contains(key)
    }
}

/// Flip a node the way the caret does, using the same two sentinel schemes.
pub fn toggle(key: &str, depth: usize, expanded: &mut HashSet<String>) {
    let k = if depth == 0 { format!("c:{key}") } else { key.to_owned() };
    if !expanded.remove(&k) {
        expanded.insert(k);
    }
}

/// What to change in the expansion set so the node at `target` is visible:
/// `(to_add, to_remove)`. Depth-0 ancestors are opened by removing their "c:" key.
pub fn open_ancestors(tree: &RootTree, root_id: i64, target: &str) -> (Vec<String>, Vec<String>) {
    let (mut add, mut remove) = (Vec::new(), Vec::new());
    let mut level: &[usize] = &tree.top;
    let mut depth = 0;
    'walk: loop {
        for &i in level {
            let n = &tree.nodes[i];
            if n.abs_path == target {
                break 'walk;
            }
            if qicasa_core::pathkey::strip_root(target, &n.abs_path).is_some_and(|r| !r.is_empty()) {
                let key = node_key(root_id, n, depth);
                if depth == 0 {
                    remove.push(format!("c:{key}"));
                } else {
                    add.push(key);
                }
                level = &n.children;
                depth += 1;
                continue 'walk;
            }
        }
        break;
    }
    (add, remove)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(id: i64, path: &str, count: i64) -> FolderRow {
        FolderRow { id, root_id: 1, path: path.to_owned(), sidecar_mtime: None, last_scanned: None, file_count: count, hidden: false }
    }

    fn tree(paths: &[(i64, &str, i64)]) -> RootTree {
        tree_under("/r", paths)
    }

    fn tree_under(root: &str, paths: &[(i64, &str, i64)]) -> RootTree {
        let rows: Vec<FolderRow> = paths.iter().map(|(id, p, c)| folder(*id, p, *c)).collect();
        let refs: Vec<&FolderRow> = rows.iter().collect();
        build_tree(&refs, root)
    }

    #[test]
    fn a_drive_root_builds_a_tree_with_clean_paths() {
        let t = tree_under("C:/", &[(1, "C:/", 2), (2, "C:/photos", 1), (3, "C:/photos/2024/x", 3)]);
        assert_eq!(segs(&t, &t.top), ["photos"]);
        let p = &t.nodes[t.top[0]];
        assert_eq!(p.abs_path, "C:/photos");
        let y = &t.nodes[p.children[0]];
        assert_eq!((y.segment.as_str(), y.abs_path.as_str(), y.folder_id), ("2024", "C:/photos/2024", None));
        assert_eq!(t.nodes[y.children[0]].abs_path, "C:/photos/2024/x");
        let (add, remove) = open_ancestors(&t, 1, "C:/photos/2024/x");
        assert_eq!((add.len(), remove.len()), (1, 1));
    }

    #[test]
    fn a_share_root_and_a_unix_slash_root_build_trees() {
        let t = tree_under("//srv/share/", &[(1, "//srv/share/a/b", 1)]);
        assert_eq!(t.nodes[t.top[0]].abs_path, "//srv/share/a");
        let t = tree_under("/", &[(1, "/a/b", 1)]);
        assert_eq!(t.nodes[t.top[0]].abs_path, "/a");
        // A drive-relative sibling is not under the root.
        let t = tree_under("C:/", &[(1, "D:/x", 1)]);
        assert_eq!(t.nodes[t.top[0]].segment, "D:");
    }

    fn segs(t: &RootTree, ids: &[usize]) -> Vec<String> {
        ids.iter().map(|&i| t.nodes[i].segment.clone()).collect()
    }

    #[test]
    fn intermediate_directories_become_virtual_nodes() {
        let t = tree(&[(1, "/r/a/b/c", 4)]);
        assert_eq!(segs(&t, &t.top), ["a"]);
        let a = &t.nodes[t.top[0]];
        assert_eq!(a.folder_id, None);
        assert_eq!(a.subtree_count, 4);
        let b = &t.nodes[a.children[0]];
        assert_eq!(b.folder_id, None);
        let c = &t.nodes[b.children[0]];
        assert_eq!((c.folder_id, c.file_count, c.abs_path.as_str()), (Some(1), 4, "/r/a/b/c"));
    }

    #[test]
    fn siblings_sort_ignoring_case() {
        let t = tree(&[(1, "/r/banana", 1), (2, "/r/Apple", 1), (3, "/r/cherry", 1)]);
        assert_eq!(segs(&t, &t.top), ["Apple", "banana", "cherry"]);
    }

    #[test]
    fn subtree_counts_add_up() {
        let t = tree(&[(1, "/r/a", 2), (2, "/r/a/x", 3), (3, "/r/a/y", 5)]);
        let a = &t.nodes[t.top[0]];
        assert_eq!((a.file_count, a.subtree_count), (2, 10));
    }

    #[test]
    fn the_root_directory_itself_has_no_node() {
        let t = tree(&[(1, "/r", 7), (2, "/r/a", 1)]);
        assert_eq!(segs(&t, &t.top), ["a"]);
    }

    #[test]
    fn expansion_uses_the_two_sentinel_schemes() {
        let mut set = HashSet::new();
        assert!(is_expanded("node:1", 0, &set));
        assert!(!is_expanded("node:2", 1, &set));
        toggle("node:1", 0, &mut set);
        toggle("node:2", 1, &mut set);
        assert!(!is_expanded("node:1", 0, &set));
        assert!(is_expanded("node:2", 1, &set));
        assert!(set.contains("c:node:1") && set.contains("node:2"));
        toggle("node:1", 0, &mut set);
        assert!(is_expanded("node:1", 0, &set));
    }

    #[test]
    fn keys_differ_for_real_and_virtual_nodes() {
        let t = tree(&[(5, "/r/a/b", 1)]);
        let a = &t.nodes[t.top[0]];
        assert_eq!(node_key(9, a, 0), "vnode:9:0:a");
        assert_eq!(node_key(9, &t.nodes[a.children[0]], 1), "node:5");
    }

    #[test]
    fn open_ancestors_lists_what_to_expand() {
        let t = tree(&[(1, "/r/a/b/c", 1)]);
        let (add, remove) = open_ancestors(&t, 1, "/r/a/b/c");
        // "a" is depth 0 (open unless c:-marked); "b" is depth 1 and must be added.
        assert_eq!(remove, ["c:vnode:1:0:a"]);
        assert_eq!(add, ["vnode:1:1:b"]);
        assert_eq!(open_ancestors(&t, 1, "/r/a"), (vec![], vec![]));
        assert_eq!(open_ancestors(&t, 1, "/elsewhere"), (vec![], vec![]));
    }
}
