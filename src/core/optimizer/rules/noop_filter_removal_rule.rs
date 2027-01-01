use crate::core::optimizer::{Expression, QueryPlanNode};
use crate::core::types::DataType;

/// Applies the no-op filter removal optimization rule.
///
/// This rule removes filter nodes that have predicates that always evaluate to true,
/// such as "1 = 1" or "true". These filters don't actually filter any rows and just
/// add unnecessary overhead.
#[must_use]
pub fn apply_noop_filter_removal_rule(plan: QueryPlanNode) -> QueryPlanNode {
    match plan {
        QueryPlanNode::Filter { input, predicate } => {
            // Check if the predicate is a no-op (always true)
            if is_always_true(&predicate) {
                // Remove the filter and return the input directly
                apply_noop_filter_removal_rule(*input)
            } else {
                // Keep the filter but recursively optimize the input
                QueryPlanNode::Filter {
                    input: Box::new(apply_noop_filter_removal_rule(*input)),
                    predicate,
                }
            }
        }
        // For other node types, recursively apply the rule to children
        QueryPlanNode::NestedLoopJoin { left, right, join_predicate } => {
            QueryPlanNode::NestedLoopJoin {
                left: Box::new(apply_noop_filter_removal_rule(*left)),
                right: Box::new(apply_noop_filter_removal_rule(*right)),
                join_predicate,
            }
        }
        QueryPlanNode::Project { input, columns } => QueryPlanNode::Project {
            input: Box::new(apply_noop_filter_removal_rule(*input)),
            columns,
        },
        QueryPlanNode::DeleteNode { input, table_name } => QueryPlanNode::DeleteNode {
            input: Box::new(apply_noop_filter_removal_rule(*input)),
            table_name,
        },
        QueryPlanNode::Aggregate { input, group_by, aggregates } => QueryPlanNode::Aggregate {
            input: Box::new(apply_noop_filter_removal_rule(*input)),
            group_by,
            aggregates,
        },
        // Leaf nodes have no children to optimize
        node @ (QueryPlanNode::TableScan { .. } | QueryPlanNode::IndexScan { .. }) => node,
    }
}

/// Evaluates a literal equality/inequality comparison only when both sides are
/// non-NULL literals of the same variant. Returns `None` for NULL, column refs,
/// or mismatched types so SQL three-valued logic is never violated.
fn eval_literal_eq(left: &Expression, right: &Expression) -> Option<bool> {
    match (left, right) {
        (Expression::Literal(DataType::Null), _) | (_, Expression::Literal(DataType::Null)) => None,
        (Expression::Literal(l), Expression::Literal(r))
            if std::mem::discriminant(l) == std::mem::discriminant(r) =>
        {
            Some(l == r)
        }
        _ => None,
    }
}

/// Iteratively checks whether `expr` always evaluates to `want_true`.
fn eval_always(root: &Expression, want_true: bool) -> bool {
    enum Frame<'a> {
        AnyRight(&'a Expression, bool),
        AllRight(&'a Expression, bool),
    }

    let mut stack: Vec<Frame<'_>> = Vec::new();
    let mut current = root;
    let mut target = want_true;

    'eval: loop {
        let val = loop {
            match current {
                Expression::UnaryOp { op, expr } if op == "NOT" => {
                    target = !target;
                    current = expr;
                }
                Expression::Literal(DataType::Boolean(b)) => break *b == target,
                Expression::BinaryOp { left, op, right }
                | Expression::CompareOp { left, op, right }
                    if op == "=" =>
                {
                    break eval_literal_eq(left, right) == Some(target);
                }
                Expression::BinaryOp { left, op, right }
                | Expression::CompareOp { left, op, right }
                    if op == "!=" =>
                {
                    break eval_literal_eq(left, right) == Some(!target);
                }
                Expression::BinaryOp { left, op, right } if target && op == "OR" => {
                    stack.push(Frame::AnyRight(right, true));
                    current = left;
                }
                Expression::BinaryOp { left, op, right } if !target && op == "AND" => {
                    stack.push(Frame::AnyRight(right, false));
                    current = left;
                }
                Expression::BinaryOp { left, op, right } if !target && op == "OR" => {
                    stack.push(Frame::AllRight(right, false));
                    current = left;
                }
                _ => break false,
            }
        };

        while let Some(frame) = stack.pop() {
            match frame {
                Frame::AnyRight(right, right_target) => {
                    if !val {
                        current = right;
                        target = right_target;
                        continue 'eval;
                    }
                }
                Frame::AllRight(right, right_target) => {
                    if val {
                        current = right;
                        target = right_target;
                        continue 'eval;
                    }
                }
            }
        }
        return val;
    }
}

/// Checks if an expression always evaluates to true
fn is_always_true(expr: &Expression) -> bool {
    eval_always(expr, true)
}
