//! DDL statement parser for `CREATE TABLE`, `DROP TABLE`, `ALTER TABLE`,
//! `CREATE [UNIQUE] INDEX`, and `DROP INDEX` with full PG/MariaDB constraints.

use super::super::relational::lexer::{Lexeme, Tok};
use crate::core::common::OxidbError;
use crate::core::query::sql::parser::Cursor;
use crate::core::types::constraints::{
    ForeignKeySpec, IndexMeta, ReferentialAction, SequenceSpec, TableConstraint,
};
use crate::core::types::schema::ColumnDef;

#[derive(Debug)]
pub(super) enum DdlStmt {
    CreateSchema {
        name: String,
        optional: bool,
    },
    CreateAs {
        temporary: bool,
        name: String,
        if_not_exists: bool,
        query: Box<crate::core::query::executor::relational::ast::ExtQuery>,
    },
    CreateTable {
        temporary: bool,
        name: String,
        if_not_exists: bool,
        columns: Vec<ColumnDef>,
        constraints: Vec<TableConstraint>,
    },
    DropTable {
        name: String,
        if_exists: bool,
        cascade: bool,
    },
    AlterTable {
        name: String,
        action: AlterAction,
    },
    CreateIndex {
        meta: IndexMeta,
        if_not_exists: bool,
    },
    DropIndex {
        name: String,
        if_exists: bool,
    },
}

#[derive(Debug)]
pub(super) enum AlterAction {
    Change { column: String, change: ColumnChange },
    AddColumn(ColumnDef),
    DropColumn { name: String, if_exists: bool },
    RenameColumn { old: String, new: String },
    RenameTable(String),
    AddConstraint(TableConstraint),
    DropConstraint { name: String, if_exists: bool },
}

#[derive(Debug)]
pub(super) enum ColumnChange {
    Nullable(bool),
    Default(Option<String>),
    Type(crate::core::common::types::ColumnType),
}

pub(super) fn parse_ddl(tokens: &[Lexeme]) -> Result<Option<DdlStmt>, OxidbError> {
    if tokens.is_empty() {
        return Ok(None);
    }
    let mut p = Cursor::new(tokens);
    if p.eat_kw("CREATE") {
        if p.eat_kw("SCHEMA") {
            let optional = p.eat_kw("IF");
            if optional {
                p.expect_kw("NOT")?;
                p.expect_kw("EXISTS")?;
            }
            let name = p.expect_ident()?;
            p.finish()?;
            return Ok(Some(DdlStmt::CreateSchema { name, optional }));
        }
        let temporary = p.eat_kw("TEMPORARY") || p.eat_kw("TEMP");
        if temporary || p.is_kw("TABLE") {
            p.expect_kw("TABLE")?;
            return p.parse_create_table(temporary).map(Some);
        }
        let unique = p.eat_kw("UNIQUE");
        if p.eat_kw("INDEX") {
            return Ok(Some(p.parse_create_index(unique)?));
        }
        return Ok(None);
    }
    if p.eat_kw("DROP") {
        if p.eat_kw("TABLE") {
            let if_exists = p.eat_if_exists()?;
            let name = p.relation_name()?;
            let cascade = if p.eat_kw("CASCADE") {
                true
            } else {
                let _ = p.eat_kw("RESTRICT");
                false
            };
            p.finish()?;
            return Ok(Some(DdlStmt::DropTable { name, if_exists, cascade }));
        }
        if p.eat_kw("INDEX") {
            let if_exists = p.eat_if_exists()?;
            let name = p.expect_ident()?;
            let _ = p.eat_kw("CASCADE") || p.eat_kw("RESTRICT");
            p.finish()?;
            return Ok(Some(DdlStmt::DropIndex { name, if_exists }));
        }
        return Ok(None);
    }
    if p.eat_kw("ALTER") && p.eat_kw("TABLE") {
        return Ok(Some(p.parse_alter_table()?));
    }
    Ok(None)
}

impl Cursor<'_> {
    fn eat_if_exists(&mut self) -> Result<bool, OxidbError> {
        if self.eat_kw("IF") {
            self.expect_kw("EXISTS")?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn parse_ident_list(&mut self) -> Result<Vec<String>, OxidbError> {
        self.expect_tok(&Tok::LParen, "'('")?;
        let mut out = Vec::new();
        loop {
            out.push(self.expect_ident()?);
            if !self.eat_tok(&Tok::Comma) {
                break;
            }
        }
        self.expect_tok(&Tok::RParen, "')'")?;
        Ok(out)
    }

    fn parse_create_table(&mut self, temporary: bool) -> Result<DdlStmt, OxidbError> {
        let if_not_exists = if self.eat_kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            true
        } else {
            false
        };
        let name = self.relation_name()?;
        if self.eat_kw("AS") {
            let query = Box::new(self.parse_query()?);
            self.finish()?;
            return Ok(DdlStmt::CreateAs { temporary, name, if_not_exists, query });
        }
        self.expect_tok(&Tok::LParen, "'('")?;
        let mut columns = Vec::new();
        let mut constraints = Vec::new();
        loop {
            if self.is_kw("CONSTRAINT")
                || self.is_kw("PRIMARY")
                || self.is_kw("UNIQUE")
                || self.is_kw("CHECK")
                || self.is_kw("FOREIGN")
            {
                constraints.push(self.parse_table_constraint()?);
            } else {
                let (col, col_fks) = self.parse_column_def()?;
                columns.push(col);
                constraints.extend(col_fks);
            }
            if !self.eat_tok(&Tok::Comma) {
                break;
            }
        }
        self.expect_tok(&Tok::RParen, "')'")?;
        self.finish()?;
        Ok(DdlStmt::CreateTable { temporary, name, if_not_exists, columns, constraints })
    }

    fn parse_create_index(&mut self, unique: bool) -> Result<DdlStmt, OxidbError> {
        let if_not_exists = if self.eat_kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            true
        } else {
            false
        };
        let name = self.expect_ident()?;
        self.expect_kw("ON")?;
        let table = self.relation_name()?;
        let columns = self.parse_ident_list()?;
        self.finish()?;
        Ok(DdlStmt::CreateIndex { meta: IndexMeta { name, table, columns, unique }, if_not_exists })
    }

    fn parse_alter_table(&mut self) -> Result<DdlStmt, OxidbError> {
        let name = self.relation_name()?;
        let action = if self.eat_kw("ALTER") {
            let _ = self.eat_kw("COLUMN");
            let column = self.expect_ident()?;
            let change = if self.is_kw("TYPE") || self.peek_at(1).is_some_and(|t| t.is_kw("DATA")) {
                if self.eat_kw("SET") {
                    self.expect_kw("DATA")?;
                }
                self.expect_kw("TYPE")?;
                let (kind, seq, _) = self.parse_column_type()?;
                if seq.is_some() {
                    return Err(OxidbError::SqlParsing("Cannot convert to SERIAL".into()));
                }
                ColumnChange::Type(kind)
            } else {
                let set = self.eat_kw("SET");
                if !set {
                    self.expect_kw("DROP")?;
                }
                if self.eat_kw("DEFAULT") {
                    ColumnChange::Default(if set {
                        Some(self.capture_default_expr()?)
                    } else {
                        None
                    })
                } else {
                    self.expect_kw("NOT")?;
                    self.expect_kw("NULL")?;
                    ColumnChange::Nullable(!set)
                }
            };
            AlterAction::Change { column, change }
        } else if self.eat_kw("ADD") {
            if self.is_kw("CONSTRAINT")
                || self.is_kw("PRIMARY")
                || self.is_kw("UNIQUE")
                || self.is_kw("CHECK")
                || self.is_kw("FOREIGN")
            {
                AlterAction::AddConstraint(self.parse_table_constraint()?)
            } else {
                let _ = self.eat_kw("COLUMN");
                let (col, _) = self.parse_column_def()?;
                AlterAction::AddColumn(col)
            }
        } else if self.eat_kw("DROP") {
            if self.eat_kw("CONSTRAINT") {
                let if_exists = self.eat_if_exists()?;
                let cname = self.expect_ident()?;
                let _ = self.eat_kw("CASCADE") || self.eat_kw("RESTRICT");
                AlterAction::DropConstraint { name: cname, if_exists }
            } else {
                let _ = self.eat_kw("COLUMN");
                let if_exists = self.eat_if_exists()?;
                let cname = self.expect_ident()?;
                AlterAction::DropColumn { name: cname, if_exists }
            }
        } else if self.eat_kw("RENAME") {
            if self.eat_kw("TO") {
                AlterAction::RenameTable(self.expect_ident()?)
            } else {
                let _ = self.eat_kw("COLUMN");
                let old = self.expect_ident()?;
                self.expect_kw("TO")?;
                let new = self.expect_ident()?;
                AlterAction::RenameColumn { old, new }
            }
        } else {
            return Err(OxidbError::SqlParsing("Unsupported ALTER TABLE action".into()));
        };
        self.finish()?;
        Ok(DdlStmt::AlterTable { name, action })
    }

    fn parse_table_constraint(&mut self) -> Result<TableConstraint, OxidbError> {
        let name = if self.eat_kw("CONSTRAINT") { Some(self.expect_ident()?) } else { None };
        if self.eat_kw("PRIMARY") {
            self.expect_kw("KEY")?;
            let cols = self.parse_ident_list()?;
            Ok(TableConstraint::PrimaryKey(cols))
        } else if self.eat_kw("UNIQUE") {
            let columns = self.parse_ident_list()?;
            Ok(TableConstraint::Unique { name, columns })
        } else if self.eat_kw("CHECK") {
            let expr_sql = self.capture_paren_expr()?;
            Ok(TableConstraint::Check { name, expr_sql })
        } else if self.eat_kw("FOREIGN") {
            self.expect_kw("KEY")?;
            let columns = self.parse_ident_list()?;
            let fk = self.parse_references_tail(name, columns)?;
            Ok(TableConstraint::ForeignKey(fk))
        } else {
            Err(OxidbError::SqlParsing("Unsupported table constraint".into()))
        }
    }

    fn parse_references_tail(
        &mut self,
        name: Option<String>,
        columns: Vec<String>,
    ) -> Result<ForeignKeySpec, OxidbError> {
        self.expect_kw("REFERENCES")?;
        let ref_table = self.relation_name()?;
        let ref_columns =
            if self.is_kw_tok(&Tok::LParen) { self.parse_ident_list()? } else { Vec::new() };
        let mut on_delete = ReferentialAction::NoAction;
        let mut on_update = ReferentialAction::NoAction;
        while self.eat_kw("ON") {
            let is_del = if self.eat_kw("DELETE") {
                true
            } else {
                self.expect_kw("UPDATE")?;
                false
            };
            let action = if self.eat_kw("CASCADE") {
                ReferentialAction::Cascade
            } else if self.eat_kw("RESTRICT") {
                ReferentialAction::Restrict
            } else if self.eat_kw("SET") {
                self.expect_kw("NULL")?;
                ReferentialAction::SetNull
            } else {
                self.expect_kw("NO")?;
                self.expect_kw("ACTION")?;
                ReferentialAction::NoAction
            };
            if is_del {
                on_delete = action;
            } else {
                on_update = action;
            }
        }
        let deferrable = self.eat_kw("DEFERRABLE");
        let initially_deferred = if deferrable && self.eat_kw("INITIALLY") {
            if self.eat_kw("IMMEDIATE") {
                false
            } else {
                self.expect_kw("DEFERRED")?;
                true
            }
        } else {
            false
        };
        Ok(ForeignKeySpec {
            name,
            columns,
            ref_table,
            ref_columns,
            on_delete,
            on_update,
            initially_deferred,
        })
    }

    fn is_kw_tok(&self, t: &Tok) -> bool {
        self.peek().is_some_and(|l| &l.tok == t)
    }

    fn parse_column_def(&mut self) -> Result<(ColumnDef, Vec<TableConstraint>), OxidbError> {
        let name = self.expect_ident()?;
        let (data_type, mut sequence, mut is_nullable) = self.parse_column_type()?;
        let mut is_primary_key = false;
        let mut is_unique = false;
        let mut is_auto_increment = sequence.is_some();
        let mut default_expr = None;
        let mut check_expr = None;
        let mut fks = Vec::new();
        loop {
            if self.eat_kw("NOT") {
                self.expect_kw("NULL")?;
                is_nullable = false;
            } else if self.eat_kw("NULL") {
                is_nullable = true;
            } else if self.eat_kw("PRIMARY") {
                self.expect_kw("KEY")?;
                is_primary_key = true;
                is_unique = true;
                is_nullable = false;
            } else if self.eat_kw("UNIQUE") {
                is_unique = true;
            } else if self.eat_kw("AUTOINCREMENT") || self.eat_kw("AUTO_INCREMENT") {
                is_auto_increment = true;
                sequence = Some(SequenceSpec::Serial);
            } else if self.eat_kw("GENERATED") {
                let always = if self.eat_kw("ALWAYS") {
                    true
                } else {
                    self.expect_kw("BY")?;
                    self.expect_kw("DEFAULT")?;
                    false
                };
                self.expect_kw("AS")?;
                self.expect_kw("IDENTITY")?;
                sequence = Some(SequenceSpec::Identity { always });
                is_auto_increment = true;
            } else if self.eat_kw("DEFAULT") {
                default_expr = Some(self.capture_default_expr()?);
            } else if self.eat_kw("CHECK") {
                check_expr = Some(self.capture_paren_expr()?);
            } else if self.is_kw("REFERENCES") {
                let fk = self.parse_references_tail(None, vec![name.clone()])?;
                fks.push(TableConstraint::ForeignKey(fk));
            } else {
                break;
            }
        }
        if is_primary_key && is_nullable {
            return Err(OxidbError::SqlParsing("PRIMARY KEY cannot be nullable".into()));
        }
        if let Some(sql) = &default_expr {
            let tokens = super::super::relational::lexer::tokenize(sql)?;
            let mut cur = Cursor::new(&tokens);
            cur.parse_expr()?;
            cur.finish()?;
            if cur.saw_dollar || cur.saw_question {
                return Err(OxidbError::SqlParsing("DEFAULT cannot have parameters".into()));
            }
        }
        Ok((
            ColumnDef {
                name,
                data_type,
                is_primary_key,
                is_unique,
                is_nullable,
                is_auto_increment,
                default_expr,
                check_expr,
                sequence,
            },
            fks,
        ))
    }
}
