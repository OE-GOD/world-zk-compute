//! Property tests for loading and checking models: random trees, model files and
//! feature vectors, compared with a plain reference or with a statement that must
//! hold for every input.

use proptest::prelude::*;
use serde_json::json;
use xgboost_remainder::circuit::{build_and_prove, CachedProver};
use xgboost_remainder::detect::{detect_model_format, FORMAT_XGBOOST};
use xgboost_remainder::lightgbm::parse_lightgbm_json;
use xgboost_remainder::model::{
    check_tree_structure, generate_model, load_xgboost_json, parse_xgboost_json, predict,
    sample_model, tree_depth, validate_model, DecisionTree, TreeNode, XgboostModel, MAX_FEATURES,
    MAX_LEAF_SLOTS, MAX_TREE_DEPTH,
};
use xgboost_remainder::random_forest::parse_random_forest_json;

// ========================================================================
// Reference checks, written as plainly as possible
// ========================================================================

/// The depth of `tree` if it is a well-formed tree: a root exists, every split's
/// children are in range, no node is a child twice, and no node is its own
/// descendant. All nodes are checked, also those the root does not reach. No depth
/// limit is applied here.
fn reference_depth(tree: &DecisionTree) -> Option<usize> {
    let nodes = &tree.nodes;
    if nodes.is_empty() {
        return None;
    }
    let mut times_a_child = vec![0usize; nodes.len()];
    for node in nodes.iter().filter(|n| !n.is_leaf) {
        for child in [node.left_child, node.right_child] {
            if child >= nodes.len() {
                return None;
            }
            times_a_child[child] += 1;
        }
    }
    if times_a_child.iter().any(|&count| count > 1) {
        return None;
    }
    // With one parent per node, a path longer than the node count is a cycle.
    fn depth_from(nodes: &[TreeNode], idx: usize, budget: usize) -> Option<usize> {
        if budget == 0 {
            return None;
        }
        let node = &nodes[idx];
        if node.is_leaf {
            return Some(0);
        }
        let left = depth_from(nodes, node.left_child, budget - 1)?;
        let right = depth_from(nodes, node.right_child, budget - 1)?;
        Some(1 + left.max(right))
    }
    for start in 0..nodes.len() {
        depth_from(nodes, start, nodes.len() + 1)?;
    }
    depth_from(nodes, 0, nodes.len() + 1)
}

/// Whether `validate_model` must accept `model`, by its documented rules.
fn reference_model_is_valid(model: &XgboostModel) -> bool {
    if model.trees.is_empty() || model.num_features > MAX_FEATURES {
        return false;
    }
    if model.num_classes > 2 && model.num_classes > model.trees.len() {
        return false;
    }
    let mut deepest = 0usize;
    for tree in &model.trees {
        match reference_depth(tree) {
            Some(depth) if depth <= MAX_TREE_DEPTH => deepest = deepest.max(depth),
            _ => return false,
        }
        let features_ok = tree
            .nodes
            .iter()
            .filter(|n| !n.is_leaf)
            .all(|n| n.feature_index >= 0 && (n.feature_index as usize) < model.num_features);
        if !features_ok {
            return false;
        }
    }
    if deepest == 0 || model.max_depth != deepest {
        return false;
    }
    let trees_padded = model.trees.len().next_power_of_two() as u128;
    (trees_padded << deepest) <= MAX_LEAF_SLOTS as u128
}

// ========================================================================
// Generators
// ========================================================================

fn leaf(value: f64) -> TreeNode {
    TreeNode {
        feature_index: -1,
        threshold: 0.0,
        left_child: 0,
        right_child: 0,
        leaf_value: value,
        is_leaf: true,
    }
}

fn split(feature_index: i32, left_child: usize, right_child: usize) -> TreeNode {
    TreeNode {
        feature_index,
        threshold: 0.5,
        left_child,
        right_child,
        leaf_value: 0.0,
        is_leaf: false,
    }
}

/// A tree of 1 to 8 nodes with arbitrary child indices (also out of range, shared,
/// or leading back up), arbitrary leaf flags and features from -2 to 5. A leaf's
/// child fields are filled with junk too: they must be ignored.
fn arbitrary_tree() -> impl Strategy<Value = DecisionTree> {
    (1usize..=8).prop_flat_map(|n| {
        prop::collection::vec(
            (
                prop::bool::weighted(0.4),
                0..n + 2,
                0..n + 2,
                -2i32..6,
                -4i32..4,
            ),
            n,
        )
        .prop_map(|raw| DecisionTree {
            nodes: raw
                .into_iter()
                .map(|(is_leaf, left, right, feature, value)| TreeNode {
                    feature_index: if is_leaf { -1 } else { feature },
                    threshold: 0.5,
                    left_child: left,
                    right_child: right,
                    leaf_value: value as f64 / 4.0,
                    is_leaf,
                })
                .collect(),
        })
    })
}

/// A chain of `splits` splits on feature 0 (leaf on the left, next split on the
/// right): a well-formed tree `splits` levels deep.
fn chain(splits: usize) -> DecisionTree {
    let mut nodes = Vec::with_capacity(2 * splits + 1);
    for i in 0..splits {
        nodes.push(split(0, 2 * i + 1, 2 * i + 2));
        nodes.push(leaf(1.0));
    }
    nodes.push(leaf(-1.0));
    DecisionTree { nodes }
}

/// Models of arbitrary trees (mostly malformed), and of chains near the depth and
/// leaf-table limits, with feature counts near MAX_FEATURES, any class count, and a
/// max_depth field that is usually but not always the true depth.
fn arbitrary_model() -> impl Strategy<Value = XgboostModel> {
    let trees = prop_oneof![
        3 => prop::collection::vec(arbitrary_tree(), 0..4),
        1 => prop::collection::vec((0usize..=MAX_TREE_DEPTH + 3).prop_map(chain), 1..4),
    ];
    let num_features = prop_oneof![
        4 => 0usize..6,
        1 => Just(MAX_FEATURES),
        1 => Just(MAX_FEATURES + 1),
    ];
    (
        trees,
        num_features,
        0usize..6,
        prop::option::weighted(0.8, Just(())),
        0usize..30,
    )
        .prop_map(
            |(trees, num_features, num_classes, true_depth, other_depth)| {
                let deepest = trees.iter().filter_map(reference_depth).max().unwrap_or(0);
                XgboostModel {
                    num_features,
                    num_classes,
                    max_depth: if true_depth.is_some() {
                        deepest
                    } else {
                        other_depth
                    },
                    trees,
                    base_score: 0.0,
                }
            },
        )
}

/// A tree whose non-leaf child indices only point forward (so it has no cycle),
/// possibly out of range or shared between parents.
fn forward_tree() -> impl Strategy<Value = DecisionTree> {
    (1usize..=8).prop_flat_map(|n| {
        prop::collection::vec((prop::bool::weighted(0.4), 0..n + 2, 0..n + 2), n).prop_map(
            move |raw| DecisionTree {
                nodes: raw
                    .into_iter()
                    .enumerate()
                    .map(|(i, (is_leaf, l, r))| {
                        // Nodes near the end have nowhere forward to point: make them leaves.
                        if is_leaf || i + 1 >= n + 2 {
                            leaf(0.5)
                        } else {
                            split(0, (i + 1).max(l), (i + 1).max(r))
                        }
                    })
                    .collect(),
            },
        )
    })
}

// ========================================================================
// Properties
// ========================================================================

proptest! {
    /// validate_model accepts exactly the models the reference accepts, and every
    /// accepted model can be evaluated on a feature vector of its size without a
    /// panic or an endless walk.
    #[test]
    fn prop_validate_model_accepts_exactly_well_formed_models(model in arbitrary_model()) {
        let expected = reference_model_is_valid(&model);
        let got = validate_model(&model);
        prop_assert_eq!(got.is_ok(), expected, "validate_model gave {:?}", got);
        if expected {
            let features = vec![0.25; model.num_features];
            let class = predict(&model, &features);
            prop_assert!(model.num_classes <= 2 && class <= 1 || (class as usize) < model.num_classes);
        }
    }

    /// check_tree_structure returns the reference depth for a well-formed tree within
    /// MAX_TREE_DEPTH and refuses every other tree, without panicking.
    #[test]
    fn prop_check_tree_structure_matches_reference(tree in prop_oneof![
        4 => arbitrary_tree(),
        1 => (0usize..=MAX_TREE_DEPTH + 3).prop_map(chain),
    ]) {
        let expected = reference_depth(&tree).filter(|&d| d <= MAX_TREE_DEPTH);
        prop_assert_eq!(check_tree_structure(&tree).ok(), expected);
    }

    /// tree_depth never panics or loops: it gives the depth of a well-formed tree and
    /// 0 for any other (out-of-range or shared children, or a cycle).
    #[test]
    fn prop_tree_depth_is_total(tree in prop_oneof![forward_tree(), arbitrary_tree()]) {
        prop_assert_eq!(tree_depth(&tree), reference_depth(&tree).unwrap_or(0));
    }
}

// ========================================================================
// Parallel-array loaders (XGBoost and scikit-learn random forest)
// ========================================================================

/// A tree shape written as nested values, independent of any node numbering.
#[derive(Debug, Clone)]
enum Shape {
    /// Leaf value in quarters.
    Leaf(i32),
    /// Split feature, left subtree, right subtree.
    Split(i32, Box<Shape>, Box<Shape>),
}

impl Shape {
    fn size(&self) -> usize {
        match self {
            Shape::Leaf(_) => 1,
            Shape::Split(_, l, r) => 1 + l.size() + r.size(),
        }
    }

    fn depth(&self) -> usize {
        match self {
            Shape::Leaf(_) => 0,
            Shape::Split(_, l, r) => 1 + l.depth().max(r.depth()),
        }
    }
}

/// Per-node arrays as both file formats write them: `left[i]`, `right[i]` are node
/// i's children (-1 on a leaf), `feature[i]` its split feature, `value[i]` its leaf
/// value in quarters, and `threshold_len` the length of the threshold array.
#[derive(Debug, Clone)]
struct RawTree {
    left: Vec<i32>,
    right: Vec<i32>,
    feature: Vec<i32>,
    threshold_len: usize,
    value: Vec<i32>,
}

/// Lay `shape` out in parallel arrays. The root is node 0; the node at preorder
/// position p >= 1 gets id `ids[p - 1]` (`ids` is a permutation of 1..size), so a
/// child can sit before or after its parent.
fn lay_out(shape: &Shape, ids: &[usize]) -> RawTree {
    fn id_of(p: usize, ids: &[usize]) -> usize {
        if p == 0 {
            0
        } else {
            ids[p - 1]
        }
    }
    /// Places the subtree at preorder position `p`; returns the position after it.
    fn place(node: &Shape, p: usize, ids: &[usize], raw: &mut RawTree) -> usize {
        let id = id_of(p, ids);
        match node {
            Shape::Leaf(v) => {
                raw.left[id] = -1;
                raw.right[id] = -1;
                raw.feature[id] = -2;
                raw.value[id] = *v;
                p + 1
            }
            Shape::Split(f, l, r) => {
                let right_p = place(l, p + 1, ids, raw);
                let end = place(r, right_p, ids, raw);
                raw.left[id] = id_of(p + 1, ids) as i32;
                raw.right[id] = id_of(right_p, ids) as i32;
                raw.feature[id] = *f;
                // A split's value is junk the loaders must ignore.
                raw.value[id] = 99;
                end
            }
        }
    }
    let n = shape.size();
    let mut raw = RawTree {
        left: vec![0; n],
        right: vec![0; n],
        feature: vec![0; n],
        threshold_len: n,
        value: vec![0; n],
    };
    place(shape, 0, ids, &mut raw);
    raw
}

/// Well-formed tree shapes: random shapes up to depth 5, and chains (a leaf on one
/// side at each level) from 1 split up to MAX_TREE_DEPTH, with the node ids shuffled.
fn well_formed_layout() -> impl Strategy<Value = (Shape, RawTree)> {
    let random = (-8i32..8)
        .prop_map(Shape::Leaf)
        .prop_recursive(5, 32, 2, |inner| {
            (0i32..4, inner.clone(), inner)
                .prop_map(|(f, l, r)| Shape::Split(f, Box::new(l), Box::new(r)))
        })
        .boxed();
    let chain = (1usize..=MAX_TREE_DEPTH, any::<bool>()).prop_map(|(splits, leaf_left)| {
        let mut shape = Shape::Leaf(-4);
        for level in 0..splits {
            let side = Box::new(Shape::Leaf(level as i32 % 8));
            shape = if leaf_left {
                Shape::Split(0, side, Box::new(shape))
            } else {
                Shape::Split(1, Box::new(shape), side)
            };
        }
        shape
    });
    prop_oneof![3 => random, 1 => chain].prop_flat_map(|shape| {
        let ids: Vec<usize> = (1..shape.size()).collect();
        (Just(shape), Just(ids).prop_shuffle()).prop_map(|(shape, ids)| {
            let raw = lay_out(&shape, &ids);
            (shape, raw)
        })
    })
}

/// Arrays that are mostly malformed: 0 to 8 nodes; child indices from -3 to n + 2
/// (so out of range, negative other than -1, pointing back up, to the node itself,
/// shared, or forming cycles); and other arrays the right length, or any length from
/// 0 to 2n + 3. Also chains just over MAX_TREE_DEPTH, well formed but too deep.
fn malformed_layout() -> impl Strategy<Value = RawTree> {
    let random = (0usize..=8).prop_flat_map(|n| {
        let n_i = n as i32;
        let len = move || prop_oneof![3 => Just(n), 1 => 0..=2 * n + 3];
        let child = move || prop_oneof![1 => Just(-1i32), 3 => -3..n_i + 3];
        (
            prop::collection::vec(child(), n),
            len().prop_flat_map(move |k| prop::collection::vec(child(), k)),
            len().prop_flat_map(|k| prop::collection::vec(0i32..4, k)),
            len(),
            len().prop_flat_map(|k| prop::collection::vec(-8i32..8, k)),
        )
            .prop_map(|(left, right, feature, threshold_len, value)| RawTree {
                left,
                right,
                feature,
                threshold_len,
                value,
            })
    });
    let too_deep = (MAX_TREE_DEPTH + 1..=MAX_TREE_DEPTH + 3).prop_map(|splits| {
        let mut shape = Shape::Leaf(0);
        for _ in 0..splits {
            shape = Shape::Split(0, Box::new(Shape::Leaf(1)), Box::new(shape));
        }
        let ids: Vec<usize> = (1..shape.size()).collect();
        lay_out(&shape, &ids)
    });
    prop_oneof![6 => random, 1 => too_deep]
}

/// The tree the format describes, or None if the arrays have unequal lengths or no
/// nodes. Node i is a leaf exactly when `left[i]` is -1; a negative child index of a
/// split names no node, so it is mapped past the end.
fn described_tree(raw: &RawTree) -> Option<DecisionTree> {
    let n = raw.left.len();
    let lens = [
        raw.right.len(),
        raw.feature.len(),
        raw.threshold_len,
        raw.value.len(),
    ];
    if n == 0 || lens.iter().any(|&k| k != n) {
        return None;
    }
    let index = |c: i32| usize::try_from(c).unwrap_or(usize::MAX);
    let nodes = (0..n)
        .map(|i| {
            if raw.left[i] == -1 {
                leaf(0.0)
            } else {
                split(raw.feature[i], index(raw.left[i]), index(raw.right[i]))
            }
        })
        .collect();
    Some(DecisionTree { nodes })
}

/// Whether the loaders must accept `raw`: equal lengths, at least one node, and a
/// well-formed tree within MAX_TREE_DEPTH by the reference.
fn should_load(raw: &RawTree) -> bool {
    described_tree(raw)
        .and_then(|t| reference_depth(&t))
        .is_some_and(|d| d <= MAX_TREE_DEPTH)
}

fn xgboost_text(raw: &RawTree) -> String {
    json!({
        "learner": {
            "learner_model_param": { "num_feature": "4" },
            "gradient_booster": { "model": { "trees": [{
                "left_children": raw.left,
                "right_children": raw.right,
                "split_indices": raw.feature,
                "split_conditions": vec![0.5f64; raw.threshold_len],
                "base_weights": raw.value.iter().map(|&v| v as f64 / 4.0).collect::<Vec<_>>(),
            }]}}
        }
    })
    .to_string()
}

fn random_forest_text(raw: &RawTree) -> String {
    json!({
        "model_type": "random_forest",
        "n_estimators": 1,
        "n_features": 4,
        "n_classes": 2,
        "trees": [{
            "children_left": raw.left,
            "children_right": raw.right,
            "feature": raw.feature,
            "threshold": vec![0.5f64; raw.threshold_len],
            "value": vec![[3, 1]; raw.value.len()],
        }]
    })
    .to_string()
}

/// Walks `tree` from node `idx` alongside `shape` and checks that each node has the
/// shape's kind and split feature, and (if `leaf_values`) the shape's leaf value.
fn matches_shape(tree: &DecisionTree, idx: usize, shape: &Shape, leaf_values: bool) -> bool {
    let Some(node) = tree.nodes.get(idx) else {
        return false;
    };
    match shape {
        Shape::Leaf(v) => node.is_leaf && (!leaf_values || node.leaf_value == *v as f64 / 4.0),
        Shape::Split(f, l, r) => {
            !node.is_leaf
                && node.feature_index == *f
                && node.threshold == 0.5
                && matches_shape(tree, node.left_child, l, leaf_values)
                && matches_shape(tree, node.right_child, r, leaf_values)
        }
    }
}

/// For a model a loader returned from `raw`: one tree, well formed, its child fields
/// exactly those of the described tree, and max_depth that tree's depth.
fn check_loaded(model: &XgboostModel, raw: &RawTree) -> Result<(), TestCaseError> {
    prop_assert_eq!(model.trees.len(), 1);
    let tree = &model.trees[0];
    let depth = check_tree_structure(tree).map_err(TestCaseError::fail)?;
    prop_assert_eq!(model.max_depth, depth);
    let described = described_tree(raw).expect("loaded arrays describe a tree");
    prop_assert_eq!(tree.nodes.len(), described.nodes.len());
    for (got, want) in tree.nodes.iter().zip(&described.nodes) {
        prop_assert_eq!(got.is_leaf, want.is_leaf);
        if !want.is_leaf {
            prop_assert_eq!(
                (got.left_child, got.right_child),
                (want.left_child, want.right_child)
            );
        }
    }
    Ok(())
}

proptest! {
    /// parse_xgboost_json loads every well-formed tree (node ids in any order, depth up
    /// to MAX_TREE_DEPTH) as the same tree: same splits, features and leaf values from
    /// the root down, and max_depth the shape's depth.
    #[test]
    fn prop_parse_xgboost_json_loads_every_well_formed_tree(
        (shape, raw) in well_formed_layout(),
    ) {
        let model = parse_xgboost_json(&xgboost_text(&raw)).map_err(TestCaseError::fail)?;
        prop_assert_eq!(model.max_depth, shape.depth());
        prop_assert_eq!(model.trees.len(), 1);
        prop_assert!(matches_shape(&model.trees[0], 0, &shape, true), "loaded {:?}", model.trees[0]);
    }

    /// parse_xgboost_json never panics on malformed arrays, and accepts exactly the
    /// arrays that describe a well-formed tree within the depth limit (by the
    /// reference); what it returns is that tree.
    #[test]
    fn prop_parse_xgboost_json_refuses_malformed_arrays(raw in malformed_layout()) {
        let parsed = parse_xgboost_json(&xgboost_text(&raw));
        prop_assert_eq!(parsed.is_ok(), should_load(&raw), "got {:?}", parsed.as_ref().err());
        if let Ok(model) = parsed {
            check_loaded(&model, &raw)?;
        }
    }

    /// parse_random_forest_json loads every well-formed tree (node ids in any order,
    /// depth up to MAX_TREE_DEPTH) with the same splits and features from the root
    /// down, and max_depth the shape's depth. Leaf values are not compared.
    #[test]
    fn prop_parse_random_forest_json_loads_every_well_formed_tree(
        (shape, raw) in well_formed_layout(),
    ) {
        let model = parse_random_forest_json(&random_forest_text(&raw)).map_err(TestCaseError::fail)?;
        prop_assert_eq!(model.max_depth, shape.depth());
        prop_assert_eq!(model.trees.len(), 1);
        prop_assert!(matches_shape(&model.trees[0], 0, &shape, false), "loaded {:?}", model.trees[0]);
    }

    /// parse_random_forest_json never panics on malformed arrays, and accepts exactly
    /// the arrays that describe a well-formed tree within the depth limit (by the
    /// reference); what it returns is that tree.
    #[test]
    fn prop_parse_random_forest_json_refuses_malformed_arrays(raw in malformed_layout()) {
        let parsed = parse_random_forest_json(&random_forest_text(&raw));
        prop_assert_eq!(parsed.is_ok(), should_load(&raw), "got {:?}", parsed.as_ref().err());
        if let Ok(model) = parsed {
            check_loaded(&model, &raw)?;
        }
    }
}

/// A LightGBM tree: split features from small values up to past u32::MAX.
#[derive(Debug, Clone)]
enum LgbmTree {
    Leaf,
    Split(u64, Box<LgbmTree>, Box<LgbmTree>),
}

impl LgbmTree {
    fn to_json(&self) -> serde_json::Value {
        match self {
            LgbmTree::Leaf => json!({"leaf_index": 0, "leaf_value": 0.5}),
            LgbmTree::Split(feature, left, right) => json!({
                "split_index": 0,
                "split_feature": feature,
                "threshold": 0.5,
                "left_child": left.to_json(),
                "right_child": right.to_json(),
            }),
        }
    }

    /// Split features in breadth-first order, the order the parser numbers nodes.
    fn features_bfs(&self) -> Vec<u64> {
        let mut out = Vec::new();
        let mut queue = std::collections::VecDeque::from([self]);
        while let Some(node) = queue.pop_front() {
            if let LgbmTree::Split(f, l, r) = node {
                out.push(*f);
                queue.push_back(l);
                queue.push_back(r);
            }
        }
        out
    }

    fn depth(&self) -> usize {
        match self {
            LgbmTree::Leaf => 0,
            LgbmTree::Split(_, l, r) => 1 + l.depth().max(r.depth()),
        }
    }
}

fn lgbm_feature() -> impl Strategy<Value = u64> {
    prop_oneof![
        4 => 0u64..8,
        1 => (i32::MAX as u64 - 1)..=(i32::MAX as u64 + 2),
        1 => ((1u64 << 32) - 1)..=((1u64 << 32) + 4),
        1 => Just(u64::MAX),
    ]
}

fn lgbm_tree() -> impl Strategy<Value = LgbmTree> {
    let shaped = Just(LgbmTree::Leaf).prop_recursive(4, 16, 2, |inner| {
        (lgbm_feature(), inner.clone(), inner)
            .prop_map(|(f, l, r)| LgbmTree::Split(f, Box::new(l), Box::new(r)))
    });
    // Chains around the depth limit, nesting well under serde_json's limit of 128.
    let deep = (1usize..=MAX_TREE_DEPTH + 6, lgbm_feature()).prop_map(|(splits, f)| {
        let mut tree = LgbmTree::Leaf;
        for _ in 0..splits {
            tree = LgbmTree::Split(f, Box::new(LgbmTree::Leaf), Box::new(tree));
        }
        tree
    });
    prop_oneof![3 => shaped, 1 => deep]
}

proptest! {
    /// parse_lightgbm_json never panics, never wraps an index: every model it returns
    /// has the feature count max_feature_idx + 1, keeps each split feature as written,
    /// and has trees within the depth limit. It refuses only indices that do not fit
    /// and trees over the depth limit.
    #[test]
    fn prop_parse_lightgbm_json_keeps_indices_or_refuses(
        tree in lgbm_tree(),
        max_feature_idx in prop_oneof![
            4 => 0u64..8,
            1 => Just(u64::MAX - 1),
            1 => Just(u64::MAX),
        ],
    ) {
        let text = json!({
            "max_feature_idx": max_feature_idx,
            "tree_info": [{ "tree_structure": tree.to_json() }],
        })
        .to_string();
        let features = tree.features_bfs();
        let should_parse = max_feature_idx < u64::MAX
            && features.iter().all(|&f| f <= i32::MAX as u64)
            && tree.depth() <= MAX_TREE_DEPTH;
        match parse_lightgbm_json(&text) {
            Ok(model) => {
                prop_assert!(should_parse);
                prop_assert_eq!(model.num_features as u64, max_feature_idx + 1);
                let got: Vec<u64> = model.trees[0]
                    .nodes
                    .iter()
                    .filter(|n| !n.is_leaf)
                    .map(|n| n.feature_index as u64)
                    .collect();
                prop_assert_eq!(got, features);
                prop_assert_eq!(model.max_depth, tree.depth());
            }
            Err(e) => prop_assert!(!should_parse, "refused a valid model: {}", e),
        }
    }

    /// A model saved in this crate's own layout is detected as XGBoost and loads back
    /// as the same model.
    #[test]
    fn prop_own_layout_is_detected_and_loads_back(
        num_trees in 1usize..4,
        depth in 1usize..4,
        num_features in 1usize..6,
        num_classes in 0usize..4,
        base_score in -8i32..8,
    ) {
        let mut model = generate_model(num_trees, depth, num_features);
        model.num_classes = num_classes;
        model.base_score = base_score as f64 / 4.0;
        // Values in multiples of 1/1024, which serde_json reads back exactly (its
        // default float parsing can be one ulp off for other decimals).
        for node in model.trees.iter_mut().flat_map(|t| t.nodes.iter_mut()) {
            node.threshold = (node.threshold * 1024.0).round() / 1024.0;
            node.leaf_value = (node.leaf_value * 1024.0).round() / 1024.0;
        }
        let text = serde_json::to_string(&model).unwrap();
        prop_assert_eq!(detect_model_format(&text), Ok(FORMAT_XGBOOST));

        let dir = std::env::temp_dir().join(format!(
            "xgboost-remainder-prop-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("model.json");
        std::fs::write(&path, &text).unwrap();
        let loaded = load_xgboost_json(&path);
        std::fs::remove_dir_all(&dir).ok();
        let loaded = loaded.map_err(TestCaseError::fail)?;
        prop_assert_eq!(serde_json::to_value(&loaded).unwrap(), serde_json::to_value(&model).unwrap());
    }
}

// ========================================================================
// Prover entry points
// ========================================================================

/// One way to break the sample model, and the parameter it uses.
fn broken_sample_model() -> impl Strategy<Value = XgboostModel> {
    (0usize..6, 0usize..3, 0usize..8, 0usize..4).prop_map(|(kind, tree, k, node)| {
        let mut model = sample_model();
        let t = tree % model.trees.len();
        let splits: Vec<usize> = (0..model.trees[t].nodes.len())
            .filter(|&i| !model.trees[t].nodes[i].is_leaf)
            .collect();
        let s = splits[node % splits.len()];
        let n = model.trees[t].nodes.len();
        match kind {
            0 => {
                model.trees[t].nodes[s].feature_index = if k % 2 == 0 {
                    (model.num_features + k) as i32
                } else {
                    -(k as i32)
                }
            }
            1 => model.trees[t].nodes[s].right_child = n + k,
            2 => model.trees[t].nodes[s].right_child = model.trees[t].nodes[s].left_child,
            3 => model.max_depth += 1 + k,
            4 => model.num_classes = model.trees.len() + 1 + k,
            _ => model.trees.clear(),
        }
        model
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// CachedProver::new refuses every model validate_model refuses, with its error,
    /// before building anything.
    #[test]
    fn prop_cached_prover_refuses_what_validate_model_refuses(model in broken_sample_model()) {
        let expected = validate_model(&model);
        prop_assert!(expected.is_err(), "the broken model was accepted");
        let got = CachedProver::new(model).err().map(|e| e.to_string());
        prop_assert_eq!(got, expected.err());
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    /// build_and_prove refuses a feature vector of any wrong length with the expected
    /// error, before proving.
    #[test]
    fn prop_build_and_prove_refuses_wrong_feature_counts(
        num_features in 1usize..6,
        len in 0usize..12,
    ) {
        prop_assume!(len != num_features);
        // One split on the last feature, so every value of the vector matters.
        let model = XgboostModel {
            num_features,
            num_classes: 2,
            max_depth: 1,
            trees: vec![DecisionTree {
                nodes: vec![split(num_features as i32 - 1, 1, 2), leaf(-1.0), leaf(1.0)],
            }],
            base_score: 0.0,
        };
        let features = vec![0.75; len];
        let err = build_and_prove(&model, &features, 1).err().map(|e| e.to_string());
        prop_assert_eq!(err, Some(format!("Expected {} features, got {}", num_features, len)));
    }
}
