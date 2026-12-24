#[cfg(test)]
mod tests {
    use crate::core::query::commands::{
        Command, ConditionValue, SelectColumnSpec, SqlConditionTree,
    };
    use crate::core::query::sql::ast::{
        AstExpressionValue, Condition, ConditionTree, SelectColumn, SelectStatement, Statement,
        TableReference,
    };
    use crate::core::query::sql::translator::translate_ast_to_command;

    #[test]
    fn test_translate_column_comparison_command() {
        // SELECT * FROM users WHERE salary > avg_salary
        let ast_stmt = Statement::Select(SelectStatement {
            columns: vec![SelectColumn::Asterisk],
            from_clause: TableReference { name: "users".to_string(), alias: None },
            joins: Vec::new(),
            condition: Some(ConditionTree::Comparison(Condition {
                column: "salary".to_string(),
                operator: ">".to_string(),
                value: AstExpressionValue::ColumnIdentifier("avg_salary".to_string()),
            })),
            group_by: None,
            having: None,
            order_by: None,
            limit: None,
        });

        let command = translate_ast_to_command(ast_stmt).unwrap();

        assert!(
            matches!(
                &command,
                Command::Select {
                    columns: SelectColumnSpec::All,
                    source,
                    condition: Some(SqlConditionTree::Comparison(simple)),
                    ..
                }
                if source == "users"
                    && simple.column == "salary"
                    && simple.operator == ">"
                    && matches!(&simple.value, ConditionValue::Column(name) if name == "avg_salary")
            ),
            "Incorrect translated column comparison: {command:?}"
        );
    }
}
