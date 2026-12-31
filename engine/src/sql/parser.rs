//! Recursive-descent SQL parser for the read-only statement boundary.

use super::{
    ast::{
        BinaryOp, Cte, CteCycle, CteSearch, Expr, FrameBound, FrameExclude, FrameUnits, FromItem,
        GroupByItem, Ident, JoinCondition, JoinKind, LimitClause, MatchRecognizeMeasure,
        MatchRecognizeSpec, OrderByItem, Quantifier, Query, SelectItem, SelectStmt, SetExpr,
        SetOpKind, Statement, TableRef, TableSample, TruthTest, UnaryOp, ValuesStmt, WindowDef,
        WindowFrame, WindowRef, WindowSpec,
    },
    error::{Span, SqlError, SqlErrorCode, SqlErrorPhase},
    lexer::{Token, TokenKind, tokenize},
    types::SqlType,
};

const RESERVED_KEYWORDS: &[&str] = &[
    "select", "from", "where", "group", "having", "order", "by", "limit", "offset", "fetch",
    "as", "and", "or", "not", "is", "null", "true", "false", "case", "when", "then", "else",
    "end", "join", "inner", "left", "right", "full", "outer", "cross", "on", "using", "union",
    "intersect", "except", "all", "distinct", "values", "with", "into", "set", "in", "between",
    "like", "exists", "over", "window", "insert", "update", "delete", "create", "drop", "alter",
    "truncate", "begin", "commit", "rollback", "cast", "escape", "extract", "filter", "nulls",
    "first", "last", "next", "only", "ties", "row", "rows", "asc", "desc", "any", "some",
    "natural", "lateral", "recursive", "range", "groups", "unbounded", "preceding", "following",
    "current", "exclude", "partition", "interval", "qualify", "tablesample", "match_recognize",
    "overlaps",
];

const DISABLED_LEADING_KEYWORDS: &[&str] = &[
    "insert", "update", "delete", "merge", "replace", "create", "drop", "alter", "truncate",
    "grant", "revoke", "begin", "start", "commit", "rollback", "savepoint", "release", "copy",
    "vacuum", "analyze", "set", "declare", "fetch", "close", "prepare", "execute", "deallocate",
];

type TableAlias = (Option<Ident>, Option<Vec<Ident>>, usize);

const MAX_EXPR_DEPTH: usize = 64;

pub fn parse_statement(source: &str) -> Result<Statement, SqlError> {
    let tokens = tokenize(source)?;
    let mut parser = Parser { source, tokens, pos: 0, depth: 0 };
    parser.parse_single_statement()
}

struct Parser<'a> {
    source: &'a str,
    tokens: Vec<Token>,
    pos: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> &Token {
        &self.tokens[self.pos]
    }

    fn peek_at(&self, offset: usize) -> Option<&Token> {
        self.tokens.get(self.pos + offset)
    }

    fn advance(&mut self) -> Token {
        let tok = self.tokens[self.pos].clone();
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        tok
    }

    fn expect(&mut self, check: impl FnOnce(&TokenKind) -> bool, msg: &str) -> Result<Token, SqlError> {
        let tok = self.peek().clone();
        if check(&tok.kind) {
            Ok(self.advance())
        } else {
            Err(self.err(SqlErrorCode::SyntaxError, msg, tok.span))
        }
    }

    fn expect_keyword(&mut self, kw: &str) -> Result<Token, SqlError> {
        let tok = self.peek().clone();
        if tok.is_keyword(kw) {
            Ok(self.advance())
        } else {
            Err(self.err(
                SqlErrorCode::SyntaxError,
                format!("expected keyword '{kw}'"),
                tok.span,
            ))
        }
    }

    fn err(&self, code: SqlErrorCode, msg: impl Into<String>, span: Span) -> SqlError {
        SqlError::new(code, SqlErrorPhase::Parse, msg).at(span, self.source)
    }

    fn enter_depth(&mut self, span: Span) -> Result<(), SqlError> {
        self.depth += 1;
        if self.depth > MAX_EXPR_DEPTH {
            return Err(self.err(
                SqlErrorCode::SyntaxError,
                "expression nesting exceeds maximum depth",
                span,
            ));
        }
        Ok(())
    }

    fn leave_depth(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn parse_single_statement(&mut self) -> Result<Statement, SqlError> {
        let first = self.peek().clone();
        if matches!(first.kind, TokenKind::Eof) {
            return Err(self.err(SqlErrorCode::SyntaxError, "empty SQL statement", first.span));
        }

        if let TokenKind::Ident(kw) = &first.kind {
            if DISABLED_LEADING_KEYWORDS.contains(&kw.as_str()) {
                return Err(self.err(
                    SqlErrorCode::FeatureNotSupported,
                    format!("statement '{kw}' is not supported in read-only SQL mode"),
                    first.span,
                ));
            }
            if kw == "with" && self.contains_disabled_write_keyword() {
                return Err(self.err(
                    SqlErrorCode::FeatureNotSupported,
                    "writable CTE is not supported in read-only SQL mode",
                    first.span,
                ));
            }
        }

        let stmt = if first.is_keyword("explain") {
            self.advance();
            let analyze = if self.peek().is_keyword("analyze") {
                self.advance();
                true
            } else {
                false
            };
            let next = self.peek().clone();
            if let TokenKind::Ident(kw) = &next.kind {
                if DISABLED_LEADING_KEYWORDS.contains(&kw.as_str()) {
                    return Err(self.err(
                        SqlErrorCode::FeatureNotSupported,
                        format!("EXPLAIN over '{kw}' is not supported in read-only SQL mode"),
                        next.span,
                    ));
                }
                if kw == "with" && self.contains_disabled_write_keyword() {
                    return Err(self.err(
                        SqlErrorCode::FeatureNotSupported,
                        "EXPLAIN over writable CTE is not supported in read-only SQL mode",
                        next.span,
                    ));
                }
            }
            if !self.is_query_start() {
                return Err(self.err(
                    SqlErrorCode::SyntaxError,
                    "expected query after EXPLAIN",
                    next.span,
                ));
            }
            Statement::Explain { analyze, query: self.parse_query()? }
        } else if self.is_query_start() {
            Statement::Query(self.parse_query()?)
        } else {
            return Err(self.err(
                SqlErrorCode::SyntaxError,
                "unexpected token in SQL statement",
                first.span,
            ));
        };

        if matches!(self.peek().kind, TokenKind::Semicolon) {
            self.advance();
        }

        let tail = self.peek().clone();
        if !matches!(tail.kind, TokenKind::Eof) {
            return Err(self.err(
                SqlErrorCode::SyntaxError,
                "unexpected trailing tokens or multiple statements",
                tail.span,
            ));
        }

        Ok(stmt)
    }

    fn is_query_start(&self) -> bool {
        self.peek().is_keyword("select")
            || self.peek().is_keyword("values")
            || self.peek().is_keyword("with")
            || matches!(self.peek().kind, TokenKind::LParen)
    }

    fn contains_disabled_write_keyword(&self) -> bool {
        for tok in &self.tokens[self.pos..] {
            match &tok.kind {
                TokenKind::Ident(kw)
                    if matches!(kw.as_str(), "insert" | "update" | "delete" | "merge") =>
                {
                    return true;
                }
                TokenKind::Semicolon => break,
                _ => {}
            }
        }
        false
    }

    fn parse_query(&mut self) -> Result<Query, SqlError> {
        let start = self.peek().span.start;
        let (with_recursive, with) = if self.peek().is_keyword("with") {
            self.parse_with_clause()?
        } else {
            (false, Vec::new())
        };

        let body = self.parse_set_expr()?;
        let order_by = self.parse_order_by()?;
        let (offset, limit) = self.parse_pagination()?;

        let end = limit
            .as_ref()
            .map(|l| l.span.end)
            .or_else(|| offset.as_ref().map(|e| e.span().end))
            .or_else(|| order_by.last().map(|o| o.span.end))
            .unwrap_or_else(|| body.span().end);

        Ok(Query {
            with_recursive,
            with,
            body,
            order_by,
            offset,
            limit,
            span: Span::new(start, end),
        })
    }

    fn parse_with_clause(&mut self) -> Result<(bool, Vec<Cte>), SqlError> {
        let with_tok = self.advance();
        let recursive = if self.peek().is_keyword("recursive") {
            self.advance();
            true
        } else {
            false
        };
        let mut ctes = Vec::new();
        loop {
            let name = self.parse_ident("expected CTE name")?;
            let col_aliases = if matches!(self.peek().kind, TokenKind::LParen) {
                self.advance();
                let mut cols = Vec::new();
                loop {
                    cols.push(self.parse_alias_ident()?);
                    if matches!(self.peek().kind, TokenKind::Comma) {
                        self.advance();
                    } else {
                        break;
                    }
                }
                self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after CTE column list")?;
                Some(cols)
            } else {
                None
            };
            self.expect_keyword("as")?;
            let materialized = if self.peek().is_keyword("materialized") {
                self.advance();
                Some(true)
            } else if self.peek().is_keyword("not")
                && self.peek_at(1).is_some_and(|t| t.is_keyword("materialized"))
            {
                self.advance();
                self.advance();
                Some(false)
            } else {
                None
            };
            self.expect(|k| matches!(k, TokenKind::LParen), "expected '(' after AS in CTE")?;
            self.enter_depth(with_tok.span)?;
            let query = self.parse_query()?;
            self.leave_depth();
            let rp = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after CTE query")?;
            let mut end = rp.span.end;
            let search = if self.peek().is_keyword("search") {
                self.advance();
                let depth_first = if self.peek().is_keyword("depth") {
                    self.advance();
                    true
                } else if self.peek().is_keyword("breadth") {
                    self.advance();
                    false
                } else {
                    return Err(self.err(SqlErrorCode::SyntaxError, "expected DEPTH or BREADTH after SEARCH", self.peek().span));
                };
                self.expect_keyword("first")?;
                self.expect_keyword("by")?;
                let mut by_cols = Vec::new();
                loop {
                    by_cols.push(self.parse_ident("expected column in SEARCH BY")?);
                    if matches!(self.peek().kind, TokenKind::Comma) { self.advance(); } else { break; }
                }
                self.expect_keyword("set")?;
                let set_col = self.parse_ident("expected column name after SET")?;
                end = set_col.span.end;
                Some(CteSearch { depth_first, by_cols, set_col })
            } else {
                None
            };
            let cycle = if self.peek().is_keyword("cycle") {
                self.advance();
                let mut cols = Vec::new();
                loop {
                    cols.push(self.parse_ident("expected column in CYCLE")?);
                    if matches!(self.peek().kind, TokenKind::Comma) { self.advance(); } else { break; }
                }
                self.expect_keyword("set")?;
                let set_col = self.parse_ident("expected cycle mark column")?;
                self.expect_keyword("using")?;
                let using_col = self.parse_ident("expected cycle path column")?;
                end = using_col.span.end;
                Some(CteCycle { cols, set_col, using_col })
            } else {
                None
            };
            let span = Span::new(name.span.start, end);
            ctes.push(Cte {
                name,
                col_aliases,
                materialized,
                query: Box::new(query),
                search,
                cycle,
                span,
            });
            if matches!(self.peek().kind, TokenKind::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        Ok((recursive, ctes))
    }

    /// Standard SQL set operator precedence:
    /// `INTERSECT` binds tighter than `UNION` and `EXCEPT` (all left-associative).
    fn parse_set_expr(&mut self) -> Result<SetExpr, SqlError> {
        let mut left = self.parse_intersect_expr()?;
        loop {
            let op = if self.peek().is_keyword("union") {
                SetOpKind::Union
            } else if self.peek().is_keyword("except") {
                SetOpKind::Except
            } else {
                break;
            };
            self.advance();
            let all = if self.peek().is_keyword("all") {
                self.advance();
                true
            } else {
                if self.peek().is_keyword("distinct") {
                    self.advance();
                }
                false
            };
            let right = self.parse_intersect_expr()?;
            let span = Span::new(left.span().start, right.span().end);
            left = SetExpr::SetOp {
                op,
                all,
                left: Box::new(left),
                right: Box::new(right),
                span,
            };
        }
        Ok(left)
    }

    fn parse_intersect_expr(&mut self) -> Result<SetExpr, SqlError> {
        let mut left = self.parse_set_term()?;
        while self.peek().is_keyword("intersect") {
            self.advance();
            let all = if self.peek().is_keyword("all") {
                self.advance();
                true
            } else {
                if self.peek().is_keyword("distinct") {
                    self.advance();
                }
                false
            };
            let right = self.parse_set_term()?;
            let span = Span::new(left.span().start, right.span().end);
            left = SetExpr::SetOp {
                op: SetOpKind::Intersect,
                all,
                left: Box::new(left),
                right: Box::new(right),
                span,
            };
        }
        Ok(left)
    }

    fn parse_set_term(&mut self) -> Result<SetExpr, SqlError> {
        if self.peek().is_keyword("select") {
            Ok(SetExpr::Select(Box::new(self.parse_select()?)))
        } else if self.peek().is_keyword("values") {
            Ok(SetExpr::Values(self.parse_values()?))
        } else if matches!(self.peek().kind, TokenKind::LParen) {
            let lp = self.advance();
            self.enter_depth(lp.span)?;
            let inner = self.parse_query()?;
            self.leave_depth();
            self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after parenthesized query")?;
            Ok(SetExpr::Parenthesized(Box::new(inner)))
        } else {
            Err(self.err(
                SqlErrorCode::SyntaxError,
                "expected SELECT, VALUES, or '('",
                self.peek().span,
            ))
        }
    }

    fn parse_order_by(&mut self) -> Result<Vec<OrderByItem>, SqlError> {
        if !self.peek().is_keyword("order") {
            return Ok(Vec::new());
        }
        self.advance();
        self.expect_keyword("by")?;
        let mut items = Vec::new();
        loop {
            let expr = self.parse_expr()?;
            let start = expr.span().start;
            let mut end = expr.span().end;
            let desc = if self.peek().is_keyword("desc") {
                end = self.advance().span.end;
                true
            } else if self.peek().is_keyword("asc") {
                end = self.advance().span.end;
                false
            } else {
                false
            };
            let nulls_first = if self.peek().is_keyword("nulls") {
                self.advance();
                if self.peek().is_keyword("first") {
                    end = self.advance().span.end;
                    Some(true)
                } else if self.peek().is_keyword("last") {
                    end = self.advance().span.end;
                    Some(false)
                } else {
                    return Err(self.err(
                        SqlErrorCode::SyntaxError,
                        "expected FIRST or LAST after NULLS",
                        self.peek().span,
                    ));
                }
            } else {
                None
            };
            items.push(OrderByItem { expr, desc, nulls_first, span: Span::new(start, end) });
            if matches!(self.peek().kind, TokenKind::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        Ok(items)
    }

    fn parse_pagination(&mut self) -> Result<(Option<Expr>, Option<LimitClause>), SqlError> {
        let mut offset: Option<Expr> = None;
        let mut limit: Option<LimitClause> = None;
        loop {
            if self.peek().is_keyword("limit") {
                let kw = self.advance();
                if limit.is_some() {
                    return Err(self.err(
                        SqlErrorCode::SyntaxError,
                        "multiple LIMIT/FETCH clauses are not permitted",
                        kw.span,
                    ));
                }
                let count = self.parse_expr()?;
                let end = count.span().end;
                limit = Some(LimitClause { count, with_ties: false, span: Span::new(kw.span.start, end) });
            } else if self.peek().is_keyword("offset") {
                let kw = self.advance();
                if offset.is_some() {
                    return Err(self.err(
                        SqlErrorCode::SyntaxError,
                        "multiple OFFSET clauses are not permitted",
                        kw.span,
                    ));
                }
                let val = self.parse_expr()?;
                if self.peek().is_keyword("row") || self.peek().is_keyword("rows") {
                    self.advance();
                }
                offset = Some(val);
            } else if self.peek().is_keyword("fetch") {
                let kw = self.advance();
                if limit.is_some() {
                    return Err(self.err(
                        SqlErrorCode::SyntaxError,
                        "multiple LIMIT/FETCH clauses are not permitted",
                        kw.span,
                    ));
                }
                if self.peek().is_keyword("first") || self.peek().is_keyword("next") {
                    self.advance();
                } else {
                    return Err(self.err(
                        SqlErrorCode::SyntaxError,
                        "expected FIRST or NEXT after FETCH",
                        self.peek().span,
                    ));
                }
                let count = self.parse_expr()?;
                if self.peek().is_keyword("row") || self.peek().is_keyword("rows") {
                    self.advance();
                }
                let with_ties = if self.peek().is_keyword("only") {
                    self.advance();
                    false
                } else if self.peek().is_keyword("with") {
                    self.advance();
                    self.expect_keyword("ties")?;
                    true
                } else {
                    return Err(self.err(
                        SqlErrorCode::SyntaxError,
                        "expected ONLY or WITH TIES after FETCH",
                        self.peek().span,
                    ));
                };
                let end = self.tokens[self.pos.saturating_sub(1)].span.end;
                limit = Some(LimitClause { count, with_ties, span: Span::new(kw.span.start, end) });
            } else {
                break;
            }
        }
        Ok((offset, limit))
    }

    fn parse_values(&mut self) -> Result<ValuesStmt, SqlError> {
        let kw = self.advance();
        let mut rows = Vec::new();
        loop {
            self.expect(|k| matches!(k, TokenKind::LParen), "expected '(' in VALUES row")?;
            let mut row = Vec::new();
            if matches!(self.peek().kind, TokenKind::RParen) {
                return Err(self.err(
                    SqlErrorCode::SyntaxError,
                    "VALUES row cannot be empty",
                    self.peek().span,
                ));
            }
            loop {
                row.push(self.parse_expr()?);
                if matches!(self.peek().kind, TokenKind::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
            let rp = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after VALUES row")?;
            rows.push(row);
            if matches!(self.peek().kind, TokenKind::Comma) {
                self.advance();
            } else {
                return Ok(ValuesStmt {
                    rows,
                    span: Span::new(kw.span.start, rp.span.end),
                });
            }
        }
    }

    fn parse_select(&mut self) -> Result<SelectStmt, SqlError> {
        let select_tok = self.advance();
        let distinct = if self.peek().is_keyword("distinct") {
            self.advance();
            true
        } else {
            if self.peek().is_keyword("all") {
                self.advance();
            }
            false
        };
        if matches!(self.peek().kind, TokenKind::Eof | TokenKind::Semicolon | TokenKind::RParen)
            || self.peek().is_keyword("from")
        {
            return Err(self.err(
                SqlErrorCode::SyntaxError,
                "expected projection expression after SELECT",
                self.peek().span,
            ));
        }

        let mut projection = Vec::new();
        loop {
            let item = self.parse_select_item()?;
            projection.push(item);
            if matches!(self.peek().kind, TokenKind::Comma) {
                self.advance();
                if matches!(self.peek().kind, TokenKind::Eof | TokenKind::Semicolon | TokenKind::RParen)
                    || self.peek().is_keyword("from")
                {
                    return Err(self.err(
                        SqlErrorCode::SyntaxError,
                        "expected expression after ','",
                        self.peek().span,
                    ));
                }
            } else {
                break;
            }
        }

        let from = if self.peek().is_keyword("from") {
            self.advance();
            let mut items = Vec::new();
            loop {
                items.push(self.parse_from_item()?);
                if matches!(self.peek().kind, TokenKind::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
            items
        } else {
            Vec::new()
        };

        let where_clause = if self.peek().is_keyword("where") {
            self.advance();
            Some(self.parse_expr()?)
        } else {
            None
        };

        let group_by = if self.peek().is_keyword("group") {
            self.advance();
            self.expect_keyword("by")?;
            let mut items = Vec::new();
            loop {
                if matches!(self.peek().kind, TokenKind::LParen)
                    && self.peek_at(1).is_some_and(|t| matches!(t.kind, TokenKind::RParen))
                {
                    self.advance();
                    self.advance();
                    items.push(GroupByItem::Empty);
                } else if self.peek().is_keyword("grouping")
                    && self.peek_at(1).is_some_and(|t| t.is_keyword("sets"))
                {
                    self.advance();
                    self.advance();
                    self.expect(|k| matches!(k, TokenKind::LParen), "expected '(' after GROUPING SETS")?;
                    let mut sets = Vec::new();
                    loop {
                        if matches!(self.peek().kind, TokenKind::LParen) {
                            self.advance();
                            let mut elems = Vec::new();
                            if !matches!(self.peek().kind, TokenKind::RParen) {
                                loop {
                                    elems.push(self.parse_expr()?);
                                    if matches!(self.peek().kind, TokenKind::Comma) { self.advance(); } else { break; }
                                }
                            }
                            self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' in GROUPING SETS")?;
                            sets.push(elems);
                        } else {
                            sets.push(vec![self.parse_expr()?]);
                        }
                        if matches!(self.peek().kind, TokenKind::Comma) { self.advance(); } else { break; }
                    }
                    self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after GROUPING SETS")?;
                    items.push(GroupByItem::GroupingSets(sets));
                } else if (self.peek().is_keyword("rollup") || self.peek().is_keyword("cube"))
                    && self.peek_at(1).is_some_and(|t| matches!(t.kind, TokenKind::LParen))
                {
                    let is_rollup = self.advance().is_keyword("rollup");
                    self.advance(); // '('
                    let mut elems = Vec::new();
                    if !matches!(self.peek().kind, TokenKind::RParen) {
                        loop {
                            elems.push(self.parse_expr()?);
                            if matches!(self.peek().kind, TokenKind::Comma) { self.advance(); } else { break; }
                        }
                    }
                    self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after ROLLUP/CUBE")?;
                    items.push(if is_rollup { GroupByItem::Rollup(elems) } else { GroupByItem::Cube(elems) });
                } else {
                    items.push(GroupByItem::Expr(Box::new(self.parse_expr()?)));
                }
                if matches!(self.peek().kind, TokenKind::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
            items
        } else {
            Vec::new()
        };

        let having = if self.peek().is_keyword("having") {
            self.advance();
            Some(self.parse_expr()?)
        } else {
            None
        };

        let windows = if self.peek().is_keyword("window") {
            self.advance();
            let mut defs = Vec::new();
            loop {
                let name = self.parse_ident("expected window name")?;
                self.expect_keyword("as")?;
                let spec = self.parse_window_spec()?;
                let span = Span::new(name.span.start, spec.span.end);
                defs.push(WindowDef { name, spec, span });
                if matches!(self.peek().kind, TokenKind::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
            defs
        } else {
            Vec::new()
        };

        let qualify = if self.peek().is_keyword("qualify") {
            self.advance();
            Some(self.parse_expr()?)
        } else {
            None
        };

        let end = qualify
            .as_ref()
            .map(|e| e.span().end)
            .or_else(|| windows.last().map(|w| w.span.end))
            .or_else(|| having.as_ref().map(|e| e.span().end))
            .or_else(|| where_clause.as_ref().map(|e| e.span().end))
            .or_else(|| from.last().map(|t| t.span().end))
            .or_else(|| {
                projection.last().map(|p| match p {
                    SelectItem::Wildcard { span, .. } | SelectItem::Expr { span, .. } => span.end,
                })
            })
            .unwrap_or(select_tok.span.end);

        Ok(SelectStmt {
            distinct,
            projection,
            from,
            where_clause,
            group_by,
            having,
            windows,
            qualify,
            span: Span::new(select_tok.span.start, end),
        })
    }

    fn parse_from_item(&mut self) -> Result<FromItem, SqlError> {
        let mut left = self.parse_from_primary()?;
        loop {
            let (kind, is_natural) = if self.peek().is_keyword("join") {
                self.advance();
                (JoinKind::Inner, false)
            } else if self.peek().is_keyword("inner") {
                self.advance();
                self.expect_keyword("join")?;
                (JoinKind::Inner, false)
            } else if self.peek().is_keyword("left") {
                self.advance();
                if self.peek().is_keyword("outer") {
                    self.advance();
                }
                self.expect_keyword("join")?;
                (JoinKind::Left, false)
            } else if self.peek().is_keyword("right") {
                self.advance();
                if self.peek().is_keyword("outer") {
                    self.advance();
                }
                self.expect_keyword("join")?;
                (JoinKind::Right, false)
            } else if self.peek().is_keyword("full") {
                self.advance();
                if self.peek().is_keyword("outer") {
                    self.advance();
                }
                self.expect_keyword("join")?;
                (JoinKind::Full, false)
            } else if self.peek().is_keyword("cross") {
                self.advance();
                self.expect_keyword("join")?;
                (JoinKind::Cross, false)
            } else if self.peek().is_keyword("natural") {
                self.advance();
                let k = if self.peek().is_keyword("left") {
                    self.advance();
                    if self.peek().is_keyword("outer") { self.advance(); }
                    JoinKind::Left
                } else if self.peek().is_keyword("right") {
                    self.advance();
                    if self.peek().is_keyword("outer") { self.advance(); }
                    JoinKind::Right
                } else if self.peek().is_keyword("full") {
                    self.advance();
                    if self.peek().is_keyword("outer") { self.advance(); }
                    JoinKind::Full
                } else {
                    if self.peek().is_keyword("inner") { self.advance(); }
                    JoinKind::Inner
                };
                self.expect_keyword("join")?;
                (k, true)
            } else {
                break;
            };

            let right = self.parse_from_primary()?;
            let condition = if is_natural {
                JoinCondition::Natural
            } else if kind == JoinKind::Cross {
                JoinCondition::None
            } else if self.peek().is_keyword("on") {
                self.advance();
                JoinCondition::On(Box::new(self.parse_expr()?))
            } else if self.peek().is_keyword("using") {
                self.advance();
                self.expect(|k| matches!(k, TokenKind::LParen), "expected '(' after USING")?;
                let mut cols = Vec::new();
                loop {
                    cols.push(self.parse_ident("expected column name in USING")?);
                    if matches!(self.peek().kind, TokenKind::Comma) {
                        self.advance();
                    } else {
                        break;
                    }
                }
                self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after USING")?;
                JoinCondition::Using(cols)
            } else {
                return Err(self.err(
                    SqlErrorCode::SyntaxError,
                    "JOIN requires ON or USING condition",
                    self.peek().span,
                ));
            };

            let end = match &condition {
                JoinCondition::None | JoinCondition::Natural => right.span().end,
                JoinCondition::On(e) => e.span().end,
                JoinCondition::Using(cols) => cols.last().map_or(right.span().end, |c| c.span.end),
            };
            let span = Span::new(left.span().start, end);
            left = FromItem::Join {
                left: Box::new(left),
                right: Box::new(right),
                kind,
                condition,
                span,
            };
        }
        Ok(left)
    }

    fn parse_from_primary(&mut self) -> Result<FromItem, SqlError> {
        let lateral = if self.peek().is_keyword("lateral") {
            self.advance();
            true
        } else {
            false
        };
        let item = if matches!(self.peek().kind, TokenKind::LParen) {
            let lp = self.advance();
            self.enter_depth(lp.span)?;
            // Distinguish derived query `(SELECT ...)` / `(VALUES ...)` / `(WITH ...)`
            // from parenthesized join `(a JOIN b ON ...)`.
            let is_subquery = self.peek().is_keyword("select")
                || self.peek().is_keyword("values")
                || self.peek().is_keyword("with");
            if is_subquery {
                let query = self.parse_query()?;
                self.leave_depth();
                let rp = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after derived table")?;
                let (alias, col_aliases, end) = self.parse_optional_table_alias(rp.span.end)?;
                FromItem::Derived {
                    query: Box::new(query),
                    lateral,
                    alias,
                    col_aliases,
                    span: Span::new(lp.span.start, end),
                }
            } else {
                let inner = self.parse_from_item()?;
                self.leave_depth();
                self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after parenthesized FROM item")?;
                inner
            }
        } else if let TokenKind::Ident(fn_name) = &self.peek().kind
            && self.peek_at(1).is_some_and(|t| matches!(t.kind, TokenKind::LParen))
        {
            let fn_name = fn_name.clone();
            if !matches!(fn_name.as_str(), "generate_series" | "unnest") {
                return Err(self.err(
                    SqlErrorCode::FeatureNotSupported,
                    "table-valued functions are not supported in read-only SQL mode",
                    self.peek().span,
                ));
            }
            let start_tok = self.advance();
            self.advance(); // '('
            let mut args = Vec::new();
            if !matches!(self.peek().kind, TokenKind::RParen) {
                loop {
                    args.push(self.parse_expr()?);
                    if matches!(self.peek().kind, TokenKind::Comma) { self.advance(); } else { break; }
                }
            }
            let rp = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after table function")?;
            let mut end = rp.span.end;
            let with_ordinality = if self.peek().is_keyword("with")
                && self.peek_at(1).is_some_and(|t| t.is_keyword("ordinality"))
            {
                self.advance();
                end = self.advance().span.end;
                true
            } else {
                false
            };
            let (alias, col_aliases, alias_end) = self.parse_optional_table_alias(end)?;
            FromItem::TableFunction {
                name: fn_name,
                args,
                with_ordinality,
                alias,
                col_aliases,
                span: Span::new(start_tok.span.start, alias_end),
            }
        } else {
            FromItem::Table(self.parse_table_ref()?)
        };

        if self.peek().is_keyword("match_recognize") {
            let start = item.span().start;
            let spec = self.parse_match_recognize()?;
            let (alias, _, end) = self.parse_optional_table_alias(spec.span.end)?;
            return Ok(FromItem::MatchRecognize {
                source: Box::new(item),
                spec,
                alias,
                span: Span::new(start, end),
            });
        }
        Ok(item)
    }

    fn parse_match_recognize(&mut self) -> Result<MatchRecognizeSpec, SqlError> {
        let mr = self.expect_keyword("match_recognize")?;
        self.expect(|k| matches!(k, TokenKind::LParen), "expected '(' after MATCH_RECOGNIZE")?;
        let mut partition_by = Vec::new();
        if self.peek().is_keyword("partition") {
            self.advance();
            self.expect_keyword("by")?;
            loop {
                partition_by.push(self.parse_expr()?);
                if matches!(self.peek().kind, TokenKind::Comma) { self.advance(); } else { break; }
            }
        }
        let order_by = self.parse_order_by()?;
        let mut measures = Vec::new();
        if self.peek().is_keyword("measures") {
            self.advance();
            loop {
                let expr = self.parse_expr()?;
                self.expect_keyword("as")?;
                let alias = self.parse_alias_ident()?;
                measures.push(MatchRecognizeMeasure { expr, alias });
                if matches!(self.peek().kind, TokenKind::Comma) { self.advance(); } else { break; }
            }
        }
        if self.peek().is_keyword("one") {
            self.advance();
            self.expect_keyword("row")?;
            self.expect_keyword("per")?;
            self.expect_keyword("match")?;
        }
        self.expect_keyword("pattern")?;
        self.expect(|k| matches!(k, TokenKind::LParen), "expected '(' after PATTERN")?;
        let mut pattern = Vec::new();
        while !matches!(self.peek().kind, TokenKind::RParen | TokenKind::Eof) {
            pattern.push(self.parse_ident("expected pattern variable")?);
        }
        self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after PATTERN")?;
        self.expect_keyword("define")?;
        let mut defines = Vec::new();
        loop {
            let var = self.parse_ident("expected DEFINE variable")?;
            self.expect_keyword("as")?;
            let pred = self.parse_expr()?;
            defines.push((var, pred));
            if matches!(self.peek().kind, TokenKind::Comma) { self.advance(); } else { break; }
        }
        let rp = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after MATCH_RECOGNIZE")?;
        Ok(MatchRecognizeSpec {
            partition_by,
            order_by,
            measures,
            pattern,
            defines,
            span: Span::new(mr.span.start, rp.span.end),
        })
    }

    fn parse_optional_table_alias(
        &mut self,
        mut end: usize,
    ) -> Result<TableAlias, SqlError> {
        let alias = if self.peek().is_keyword("as") {
            self.advance();
            let a = self.parse_alias_ident()?;
            end = a.span.end;
            Some(a)
        } else if self.is_implicit_alias_start() {
            let a = self.parse_alias_ident()?;
            end = a.span.end;
            Some(a)
        } else {
            None
        };

        let col_aliases = if alias.is_some() && matches!(self.peek().kind, TokenKind::LParen) {
            self.advance();
            let mut cols = Vec::new();
            loop {
                cols.push(self.parse_alias_ident()?);
                if matches!(self.peek().kind, TokenKind::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
            let rp = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after column alias list")?;
            end = rp.span.end;
            Some(cols)
        } else {
            None
        };

        Ok((alias, col_aliases, end))
    }

    fn parse_select_item(&mut self) -> Result<SelectItem, SqlError> {
        if matches!(self.peek().kind, TokenKind::Star) {
            let tok = self.advance();
            return Ok(SelectItem::Wildcard { qualifier: None, span: tok.span });
        }

        if matches!(self.peek().kind, TokenKind::Ident(_) | TokenKind::QuotedIdent(_))
            && self.peek_at(1).is_some_and(|t| matches!(t.kind, TokenKind::Dot))
            && self.peek_at(2).is_some_and(|t| matches!(t.kind, TokenKind::Star))
        {
            let qualifier = self.parse_ident("expected table qualifier")?;
            self.advance();
            let star = self.advance();
            let span = Span::new(qualifier.span.start, star.span.end);
            return Ok(SelectItem::Wildcard { qualifier: Some(qualifier), span });
        }

        let expr = self.parse_expr()?;
        let start = expr.span().start;
        let alias = if self.peek().is_keyword("as") {
            self.advance();
            Some(self.parse_alias_ident()?)
        } else if self.is_implicit_alias_start() {
            Some(self.parse_alias_ident()?)
        } else {
            None
        };
        let end = alias.as_ref().map_or(expr.span().end, |a| a.span.end);
        Ok(SelectItem::Expr { expr: Box::new(expr), alias, span: Span::new(start, end) })
    }

    fn is_implicit_alias_start(&self) -> bool {
        match &self.peek().kind {
            TokenKind::QuotedIdent(_) => true,
            TokenKind::Ident(s) => !RESERVED_KEYWORDS.contains(&s.as_str()),
            _ => false,
        }
    }

    fn parse_table_ref(&mut self) -> Result<TableRef, SqlError> {
        let mut parts = vec![self.parse_ident("expected table name")?];
        while matches!(self.peek().kind, TokenKind::Dot) {
            self.advance();
            parts.push(self.parse_ident("expected identifier after '.'")?);
            if parts.len() > 3 {
                let last = parts.last().unwrap().span;
                return Err(self.err(
                    SqlErrorCode::SyntaxError,
                    "table name cannot have more than three qualifiers",
                    last,
                ));
            }
        }
        let start = parts[0].span.start;
        let mut last_end = parts.last().unwrap().span.end;
        let sample = if self.peek().is_keyword("tablesample") {
            self.advance();
            if self.peek().is_keyword("bernoulli") || self.peek().is_keyword("system") {
                self.advance();
            }
            self.expect(|k| matches!(k, TokenKind::LParen), "expected '(' after TABLESAMPLE method")?;
            let percent = Box::new(self.parse_expr()?);
            last_end = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after TABLESAMPLE percent")?.span.end;
            let repeatable = if self.peek().is_keyword("repeatable") {
                self.advance();
                self.expect(|k| matches!(k, TokenKind::LParen), "expected '(' after REPEATABLE")?;
                let seed = Box::new(self.parse_expr()?);
                last_end = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after REPEATABLE seed")?.span.end;
                Some(seed)
            } else {
                None
            };
            Some(TableSample { percent, repeatable })
        } else {
            None
        };
        let (alias, col_aliases, end) = self.parse_optional_table_alias(last_end)?;
        Ok(TableRef { parts, sample, alias, col_aliases, span: Span::new(start, end) })
    }

    fn parse_expr(&mut self) -> Result<Expr, SqlError> {
        self.parse_or()
    }

    fn parse_or(&mut self) -> Result<Expr, SqlError> {
        let mut left = self.parse_and()?;
        while self.peek().is_keyword("or") {
            self.advance();
            let right = self.parse_and()?;
            let span = Span::new(left.span().start, right.span().end);
            left = Expr::Binary {
                op: BinaryOp::Or,
                left: Box::new(left),
                right: Box::new(right),
                span,
            };
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Expr, SqlError> {
        let mut left = self.parse_not()?;
        while self.peek().is_keyword("and") {
            self.advance();
            let right = self.parse_not()?;
            let span = Span::new(left.span().start, right.span().end);
            left = Expr::Binary {
                op: BinaryOp::And,
                left: Box::new(left),
                right: Box::new(right),
                span,
            };
        }
        Ok(left)
    }

    fn parse_not(&mut self) -> Result<Expr, SqlError> {
        if self.peek().is_keyword("not") {
            let tok = self.advance();
            self.enter_depth(tok.span)?;
            let inner = self.parse_not()?;
            self.leave_depth();
            let span = Span::new(tok.span.start, inner.span().end);
            return Ok(Expr::Unary {
                op: UnaryOp::Not,
                expr: Box::new(inner),
                span,
            });
        }
        self.parse_predicate()
    }

    fn parse_predicate(&mut self) -> Result<Expr, SqlError> {
        let left = self.parse_concat()?;

        // `IS [NOT] (NULL | TRUE | FALSE | UNKNOWN | DISTINCT FROM expr)`
        if self.peek().is_keyword("is") {
            self.advance();
            let negated = if self.peek().is_keyword("not") {
                self.advance();
                true
            } else {
                false
            };
            if self.peek().is_keyword("null") {
                let end_tok = self.advance();
                return Ok(Expr::IsNull {
                    span: Span::new(left.span().start, end_tok.span.end),
                    expr: Box::new(left),
                    negated,
                });
            }
            if self.peek().is_keyword("true") {
                let end_tok = self.advance();
                return Ok(Expr::IsTruth {
                    span: Span::new(left.span().start, end_tok.span.end),
                    expr: Box::new(left),
                    test: TruthTest::True,
                    negated,
                });
            }
            if self.peek().is_keyword("false") {
                let end_tok = self.advance();
                return Ok(Expr::IsTruth {
                    span: Span::new(left.span().start, end_tok.span.end),
                    expr: Box::new(left),
                    test: TruthTest::False,
                    negated,
                });
            }
            if self.peek().is_keyword("unknown") {
                let end_tok = self.advance();
                return Ok(Expr::IsTruth {
                    span: Span::new(left.span().start, end_tok.span.end),
                    expr: Box::new(left),
                    test: TruthTest::Unknown,
                    negated,
                });
            }
            if self.peek().is_keyword("distinct") {
                self.advance();
                self.expect_keyword("from")?;
                let right = self.parse_concat()?;
                let span = Span::new(left.span().start, right.span().end);
                return Ok(Expr::Binary {
                    op: if negated {
                        BinaryOp::IsNotDistinctFrom
                    } else {
                        BinaryOp::IsDistinctFrom
                    },
                    left: Box::new(left),
                    right: Box::new(right),
                    span,
                });
            }
            if self.peek().is_keyword("json") {
                let end = self.advance().span.end;
                let span = Span::new(left.span().start, end);
                return Ok(Expr::IsJson { expr: Box::new(left), negated, span });
            }
            return Err(self.err(
                SqlErrorCode::SyntaxError,
                "expected NULL, TRUE, FALSE, UNKNOWN, JSON, or DISTINCT FROM after IS",
                self.peek().span,
            ));
        }

        if self.peek().is_keyword("overlaps") {
            self.advance();
            let right = self.parse_concat()?;
            let span = Span::new(left.span().start, right.span().end);
            return Ok(Expr::Overlaps { left: Box::new(left), right: Box::new(right), span });
        }

        // `[NOT] (BETWEEN | IN | LIKE)`
        let (negated, has_not) = if self.peek().is_keyword("not")
            && self
                .peek_at(1)
                .is_some_and(|t| t.is_keyword("between") || t.is_keyword("in") || t.is_keyword("like"))
        {
            self.advance();
            (true, true)
        } else {
            (false, false)
        };

        if self.peek().is_keyword("between") {
            self.advance();
            let low = self.parse_concat()?;
            self.expect_keyword("and")?;
            let high = self.parse_concat()?;
            let span = Span::new(left.span().start, high.span().end);
            return Ok(Expr::Between {
                expr: Box::new(left),
                low: Box::new(low),
                high: Box::new(high),
                negated,
                span,
            });
        }

        if self.peek().is_keyword("in") {
            self.advance();
            let lp = self.expect(|k| matches!(k, TokenKind::LParen), "expected '(' after IN")?;
            if self.peek().is_keyword("select")
                || self.peek().is_keyword("values")
                || self.peek().is_keyword("with")
            {
                self.enter_depth(lp.span)?;
                let query = self.parse_query()?;
                self.leave_depth();
                let rp = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after IN subquery")?;
                let start = left.span().start;
                return Ok(Expr::InSubquery {
                    expr: Box::new(left),
                    query: Box::new(query),
                    negated,
                    span: Span::new(start, rp.span.end),
                });
            }
            if matches!(self.peek().kind, TokenKind::RParen) {
                return Err(self.err(
                    SqlErrorCode::SyntaxError,
                    "empty IN list is not permitted",
                    self.peek().span,
                ));
            }
            let mut list = Vec::new();
            loop {
                list.push(self.parse_expr()?);
                if matches!(self.peek().kind, TokenKind::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
            let rp = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after IN list")?;
            let start = left.span().start;
            return Ok(Expr::InList {
                span: Span::new(start, rp.span.end),
                expr: Box::new(left),
                list,
                negated,
            });
        }

        if self.peek().is_keyword("like") {
            self.advance();
            let pattern = self.parse_concat()?;
            let escape = if self.peek().is_keyword("escape") {
                self.advance();
                Some(Box::new(self.parse_concat()?))
            } else {
                None
            };
            let end = escape.as_ref().map_or(pattern.span().end, |e| e.span().end);
            let start = left.span().start;
            return Ok(Expr::Like {
                expr: Box::new(left),
                pattern: Box::new(pattern),
                escape,
                negated,
                span: Span::new(start, end),
            });
        }
        debug_assert!(!has_not);

        let op = match self.peek().kind {
            TokenKind::Eq => Some(BinaryOp::Eq),
            TokenKind::NotEq => Some(BinaryOp::NotEq),
            TokenKind::Lt => Some(BinaryOp::Lt),
            TokenKind::LtEq => Some(BinaryOp::LtEq),
            TokenKind::Gt => Some(BinaryOp::Gt),
            TokenKind::GtEq => Some(BinaryOp::GtEq),
            _ => None,
        };

        if let Some(op) = op {
            self.advance();
            // Quantified comparison: `op (ANY | SOME | ALL) (query)`
            if self.peek().is_keyword("any")
                || self.peek().is_keyword("some")
                || self.peek().is_keyword("all")
            {
                let qtok = self.advance();
                let quantifier = if qtok.is_keyword("all") {
                    Quantifier::All
                } else {
                    Quantifier::Any
                };
                self.expect(|k| matches!(k, TokenKind::LParen), "expected '(' after ANY/SOME/ALL")?;
                self.enter_depth(qtok.span)?;
                let query = self.parse_query()?;
                self.leave_depth();
                let rp = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after subquery")?;
                let start = left.span().start;
                return Ok(Expr::QuantifiedCompare {
                    op,
                    quantifier,
                    expr: Box::new(left),
                    query: Box::new(query),
                    span: Span::new(start, rp.span.end),
                });
            }
            let right = self.parse_concat()?;
            if matches!(
                self.peek().kind,
                TokenKind::Eq
                    | TokenKind::NotEq
                    | TokenKind::Lt
                    | TokenKind::LtEq
                    | TokenKind::Gt
                    | TokenKind::GtEq
            ) {
                return Err(self.err(
                    SqlErrorCode::SyntaxError,
                    "chained comparison is not supported",
                    self.peek().span,
                ));
            }
            let span = Span::new(left.span().start, right.span().end);
            return Ok(Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
                span,
            });
        }

        Ok(left)
    }

    fn parse_concat(&mut self) -> Result<Expr, SqlError> {
        let mut left = self.parse_additive()?;
        while matches!(self.peek().kind, TokenKind::Concat) {
            self.advance();
            let right = self.parse_additive()?;
            let span = Span::new(left.span().start, right.span().end);
            left = Expr::Binary {
                op: BinaryOp::Concat,
                left: Box::new(left),
                right: Box::new(right),
                span,
            };
        }
        Ok(left)
    }

    fn parse_additive(&mut self) -> Result<Expr, SqlError> {
        let mut left = self.parse_multiplicative()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::Plus => BinaryOp::Add,
                TokenKind::Minus => BinaryOp::Sub,
                _ => break,
            };
            self.advance();
            let right = self.parse_multiplicative()?;
            let span = Span::new(left.span().start, right.span().end);
            left = Expr::Binary { op, left: Box::new(left), right: Box::new(right), span };
        }
        Ok(left)
    }

    fn parse_multiplicative(&mut self) -> Result<Expr, SqlError> {
        let mut left = self.parse_unary()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::Star => BinaryOp::Mul,
                TokenKind::Slash => BinaryOp::Div,
                TokenKind::Percent => BinaryOp::Mod,
                _ => break,
            };
            self.advance();
            let right = self.parse_unary()?;
            let span = Span::new(left.span().start, right.span().end);
            left = Expr::Binary { op, left: Box::new(left), right: Box::new(right), span };
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<Expr, SqlError> {
        match self.peek().kind {
            TokenKind::Minus => {
                let minus = self.advance();
                match self.peek().kind.clone() {
                    TokenKind::Integer(raw) => {
                        let num_tok = self.advance();
                        let expr = Expr::IntLiteral {
                            raw,
                            negative: true,
                            span: Span::new(minus.span.start, num_tok.span.end),
                        };
                        return self.parse_postfix_cast(expr);
                    }
                    TokenKind::Decimal(raw) => {
                        let num_tok = self.advance();
                        let expr = Expr::DecimalLiteral {
                            raw,
                            negative: true,
                            span: Span::new(minus.span.start, num_tok.span.end),
                        };
                        return self.parse_postfix_cast(expr);
                    }
                    TokenKind::Float(raw) => {
                        let num_tok = self.advance();
                        let expr = Expr::FloatLiteral {
                            raw,
                            negative: true,
                            span: Span::new(minus.span.start, num_tok.span.end),
                        };
                        return self.parse_postfix_cast(expr);
                    }
                    _ => {}
                }
                self.enter_depth(minus.span)?;
                let inner = self.parse_unary()?;
                self.leave_depth();
                let span = Span::new(minus.span.start, inner.span().end);
                Ok(Expr::Unary { op: UnaryOp::Neg, expr: Box::new(inner), span })
            }
            TokenKind::Plus => {
                let plus = self.advance();
                match self.peek().kind.clone() {
                    TokenKind::Integer(raw) => {
                        let num_tok = self.advance();
                        let expr = Expr::IntLiteral {
                            raw,
                            negative: false,
                            span: Span::new(plus.span.start, num_tok.span.end),
                        };
                        return self.parse_postfix_cast(expr);
                    }
                    TokenKind::Decimal(raw) => {
                        let num_tok = self.advance();
                        let expr = Expr::DecimalLiteral {
                            raw,
                            negative: false,
                            span: Span::new(plus.span.start, num_tok.span.end),
                        };
                        return self.parse_postfix_cast(expr);
                    }
                    TokenKind::Float(raw) => {
                        let num_tok = self.advance();
                        let expr = Expr::FloatLiteral {
                            raw,
                            negative: false,
                            span: Span::new(plus.span.start, num_tok.span.end),
                        };
                        return self.parse_postfix_cast(expr);
                    }
                    _ => {}
                }
                self.enter_depth(plus.span)?;
                let inner = self.parse_unary()?;
                self.leave_depth();
                let span = Span::new(plus.span.start, inner.span().end);
                Ok(Expr::Unary { op: UnaryOp::Pos, expr: Box::new(inner), span })
            }
            _ => {
                let expr = self.parse_primary()?;
                self.parse_postfix_cast(expr)
            }
        }
    }

    fn parse_postfix_cast(&mut self, mut expr: Expr) -> Result<Expr, SqlError> {
        loop {
            if matches!(self.peek().kind, TokenKind::DoubleColon) {
                self.advance();
                let (target, time_precision, end) = self.parse_type_name()?;
                let span = Span::new(expr.span().start, end);
                expr = Expr::Cast { expr: Box::new(expr), target, time_precision, span };
            } else if self.peek().is_keyword("at")
                && self.peek_at(1).is_some_and(|t| t.is_keyword("time"))
                && self.peek_at(2).is_some_and(|t| t.is_keyword("zone"))
            {
                self.advance();
                self.advance();
                self.advance();
                let zone = self.parse_primary()?;
                let span = Span::new(expr.span().start, zone.span().end);
                expr = Expr::AtTimeZone { expr: Box::new(expr), zone: Box::new(zone), span };
            } else if matches!(self.peek().kind, TokenKind::LBracket) {
                self.advance();
                let index = self.parse_expr()?;
                let rb = self.expect(|k| matches!(k, TokenKind::RBracket), "expected ']' after array subscript")?;
                let span = Span::new(expr.span().start, rb.span.end);
                expr = Expr::Subscript { expr: Box::new(expr), index: Box::new(index), span };
            } else {
                break;
            }
        }
        Ok(expr)
    }

    fn parse_type_name(&mut self) -> Result<(SqlType, Option<u8>, usize), SqlError> {
        let tok = self.advance();
        let TokenKind::Ident(name) = tok.kind else {
            return Err(self.err(SqlErrorCode::SyntaxError, "expected data type name", tok.span));
        };
        let mut end = tok.span.end;
        let mut time_precision = None;
        let ty = match name.as_str() {
            "bool" | "boolean" => SqlType::Boolean,
            "smallint" | "int2" => SqlType::SmallInt,
            "int" | "integer" | "int4" => SqlType::Integer,
            "bigint" | "int8" => SqlType::BigInt,
            "real" | "float4" => SqlType::Real,
            "double" | "float" | "float8" => {
                if name == "double" && self.peek().is_keyword("precision") {
                    end = self.advance().span.end;
                }
                SqlType::Double
            }
            "char" | "character" => {
                let mut len = 1u32;
                if matches!(self.peek().kind, TokenKind::LParen) {
                    self.advance();
                    let len_tok = self.expect(|k| matches!(k, TokenKind::Integer(_)), "expected positive integer length")?;
                    if let TokenKind::Integer(raw) = len_tok.kind {
                        len = raw.parse().unwrap_or(0);
                        if len == 0 {
                            return Err(self.err(SqlErrorCode::InvalidParameterValue, "CHAR length must be positive", len_tok.span));
                        }
                    }
                    end = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')'")?.span.end;
                }
                SqlType::Char(len)
            }
            "varchar" | "text" | "string" => {
                let mut bounded: Option<u32> = None;
                if matches!(self.peek().kind, TokenKind::LParen) {
                    self.advance();
                    let len_tok = self.expect(|k| matches!(k, TokenKind::Integer(_)), "expected positive integer length")?;
                    if let TokenKind::Integer(raw) = len_tok.kind {
                        let n: u32 = raw.parse().unwrap_or(0);
                        if n == 0 {
                            return Err(self.err(SqlErrorCode::InvalidParameterValue, "VARCHAR length must be positive", len_tok.span));
                        }
                        bounded = Some(n);
                    }
                    end = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')'")?.span.end;
                }
                match bounded {
                    Some(n) => SqlType::VarcharBounded(n),
                    None => SqlType::Varchar,
                }
            }
            "varbinary" | "bytea" | "blob" => SqlType::Varbinary,
            "decimal" | "numeric" => {
                let mut precision = 38u8;
                let mut scale = 0u8;
                if matches!(self.peek().kind, TokenKind::LParen) {
                    self.advance();
                    let p_tok = self.expect(|k| matches!(k, TokenKind::Integer(_)), "expected decimal precision")?;
                    if let TokenKind::Integer(raw) = p_tok.kind {
                        let p: i64 = raw.parse().unwrap_or(0);
                        if !(1..=38).contains(&p) {
                            return Err(self.err(SqlErrorCode::InvalidParameterValue, "DECIMAL precision must be between 1 and 38", p_tok.span));
                        }
                        precision = p as u8;
                    }
                    if matches!(self.peek().kind, TokenKind::Comma) {
                        self.advance();
                        let s_tok = self.expect(|k| matches!(k, TokenKind::Integer(_)), "expected decimal scale")?;
                        if let TokenKind::Integer(raw) = s_tok.kind {
                            let s: i64 = raw.parse().unwrap_or(-1);
                            if s < 0 || s > i64::from(precision) {
                                return Err(self.err(SqlErrorCode::InvalidParameterValue, "DECIMAL scale must be between 0 and precision", s_tok.span));
                            }
                            scale = s as u8;
                        }
                    }
                    end = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')'")?.span.end;
                }
                SqlType::Decimal { precision, scale }
            }
            "date" => SqlType::Date,
            "time" => {
                if matches!(self.peek().kind, TokenKind::LParen) {
                    self.advance();
                    let p_tok = self.expect(|k| matches!(k, TokenKind::Integer(_)), "expected precision")?;
                    if let TokenKind::Integer(raw) = p_tok.kind {
                        let p: u8 = raw.parse().unwrap_or(9);
                        if p > 9 { return Err(self.err(SqlErrorCode::InvalidParameterValue, "TIME precision must be 0..=9", p_tok.span)); }
                        time_precision = Some(p);
                    }
                    end = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')'")?.span.end;
                }
                SqlType::Time
            }
            "timestamp" => {
                if matches!(self.peek().kind, TokenKind::LParen) {
                    self.advance();
                    let p_tok = self.expect(|k| matches!(k, TokenKind::Integer(_)), "expected precision")?;
                    if let TokenKind::Integer(raw) = p_tok.kind {
                        let p: u8 = raw.parse().unwrap_or(9);
                        if p > 9 { return Err(self.err(SqlErrorCode::InvalidParameterValue, "TIMESTAMP precision must be 0..=9", p_tok.span)); }
                        time_precision = Some(p);
                    }
                    end = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')'")?.span.end;
                }
                if self.peek().is_keyword("with") {
                    self.advance();
                    self.expect_keyword("time")?;
                    end = self.expect_keyword("zone")?.span.end;
                    SqlType::TimestampTz
                } else {
                    if self.peek().is_keyword("without") {
                        self.advance();
                        self.expect_keyword("time")?;
                        end = self.expect_keyword("zone")?.span.end;
                    }
                    SqlType::Timestamp
                }
            }
            "timestamptz" => {
                if matches!(self.peek().kind, TokenKind::LParen) {
                    self.advance();
                    let p_tok = self.expect(|k| matches!(k, TokenKind::Integer(_)), "expected precision")?;
                    if let TokenKind::Integer(raw) = p_tok.kind {
                        let p: u8 = raw.parse().unwrap_or(9);
                        if p > 9 { return Err(self.err(SqlErrorCode::InvalidParameterValue, "TIMESTAMPTZ precision must be 0..=9", p_tok.span)); }
                        time_precision = Some(p);
                    }
                    end = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')'")?.span.end;
                }
                SqlType::TimestampTz
            }
            _ => return Err(self.err(SqlErrorCode::SyntaxError, format!("unknown data type '{name}'"), tok.span)),
        };
        Ok((ty, time_precision, end))
    }

    fn parse_primary(&mut self) -> Result<Expr, SqlError> {
        let tok = self.peek().clone();
        match &tok.kind {
            TokenKind::LParen => {
                self.advance();
                self.enter_depth(tok.span)?;
                if self.peek().is_keyword("select")
                    || self.peek().is_keyword("values")
                    || self.peek().is_keyword("with")
                {
                    let query = self.parse_query()?;
                    self.leave_depth();
                    let rp = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after subquery")?;
                    return Ok(Expr::Subquery {
                        query: Box::new(query),
                        span: Span::new(tok.span.start, rp.span.end),
                    });
                }
                let first = self.parse_expr()?;
                if matches!(self.peek().kind, TokenKind::Comma) {
                    let mut items = vec![first];
                    while matches!(self.peek().kind, TokenKind::Comma) {
                        self.advance();
                        items.push(self.parse_expr()?);
                    }
                    self.leave_depth();
                    let rp = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after row value")?;
                    return Ok(Expr::Row {
                        items,
                        span: Span::new(tok.span.start, rp.span.end),
                    });
                }
                self.leave_depth();
                self.expect(|k| matches!(k, TokenKind::RParen), "expected ')'")?;
                Ok(first)
            }
            TokenKind::Integer(raw) => {
                let raw = raw.clone();
                self.advance();
                Ok(Expr::IntLiteral { raw, negative: false, span: tok.span })
            }
            TokenKind::Decimal(raw) => {
                let raw = raw.clone();
                self.advance();
                Ok(Expr::DecimalLiteral { raw, negative: false, span: tok.span })
            }
            TokenKind::Float(raw) => {
                let raw = raw.clone();
                self.advance();
                Ok(Expr::FloatLiteral { raw, negative: false, span: tok.span })
            }
            TokenKind::StringLit(value) => {
                let value = value.clone();
                self.advance();
                Ok(Expr::StringLiteral { value, span: tok.span })
            }
            TokenKind::HexLit(value) => {
                let value = value.clone();
                self.advance();
                Ok(Expr::HexLiteral { value, span: tok.span })
            }
            TokenKind::Param(index) => {
                let index = *index;
                self.advance();
                Ok(Expr::Param { index, span: tok.span })
            }
            TokenKind::Ident(kw) if kw == "true" => {
                self.advance();
                Ok(Expr::BoolLiteral { value: true, span: tok.span })
            }
            TokenKind::Ident(kw) if kw == "false" => {
                self.advance();
                Ok(Expr::BoolLiteral { value: false, span: tok.span })
            }
            TokenKind::Ident(kw) if kw == "null" => {
                self.advance();
                Ok(Expr::NullLiteral { span: tok.span })
            }
            TokenKind::Ident(kw) if kw == "exists" => {
                self.advance();
                self.expect(|k| matches!(k, TokenKind::LParen), "expected '(' after EXISTS")?;
                self.enter_depth(tok.span)?;
                let query = self.parse_query()?;
                self.leave_depth();
                let rp = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after EXISTS subquery")?;
                Ok(Expr::Exists {
                    query: Box::new(query),
                    span: Span::new(tok.span.start, rp.span.end),
                })
            }
            TokenKind::Ident(kw) if kw == "current_date" => {
                self.advance();
                Ok(Expr::CurrentDate { span: tok.span })
            }
            TokenKind::Ident(kw) if kw == "current_timestamp" => {
                self.advance();
                Ok(Expr::CurrentTimestamp { span: tok.span })
            }
            TokenKind::Ident(kw) if kw == "interval" => {
                self.advance();
                let lit = self.expect(|k| matches!(k, TokenKind::StringLit(_)), "expected string literal after INTERVAL")?;
                let TokenKind::StringLit(raw) = lit.kind else { unreachable!() };
                let unit_tok = self.advance();
                let TokenKind::Ident(unit) = unit_tok.kind else {
                    return Err(self.err(SqlErrorCode::SyntaxError, "expected INTERVAL unit (YEAR, MONTH, DAY, HOUR, MINUTE, SECOND)", unit_tok.span));
                };
                Ok(Expr::IntervalLiteral {
                    raw,
                    unit,
                    span: Span::new(tok.span.start, unit_tok.span.end),
                })
            }
            TokenKind::Ident(kw) if kw == "case" => self.parse_case(),
            TokenKind::Ident(kw) if kw == "cast" => self.parse_cast(),
            TokenKind::Ident(kw) if kw == "extract" => self.parse_extract(),
            TokenKind::Ident(kw) if kw == "coalesce" => self.parse_coalesce(),
            TokenKind::Ident(kw) if kw == "nullif" => self.parse_nullif(),
            TokenKind::Ident(kw)
                if kw == "position"
                    && self.peek_at(1).is_some_and(|t| matches!(t.kind, TokenKind::LParen)) =>
            {
                let start_tok = self.advance();
                self.advance(); // '('
                let needle = self.parse_concat()?;
                self.expect_keyword("in")?;
                let haystack = self.parse_expr()?;
                let rp = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after POSITION")?;
                Ok(Expr::FunctionCall {
                    name: "position".to_owned(),
                    args: vec![needle, haystack],
                    span: Span::new(start_tok.span.start, rp.span.end),
                })
            }
            // Typed temporal literal: `DATE '...'`, `TIME '...'`, `TIMESTAMP [WITH TIME ZONE] '...'`
            TokenKind::Ident(kw)
                if matches!(kw.as_str(), "date" | "time" | "timestamp" | "timestamptz")
                    && (self.peek_at(1).is_some_and(|t| matches!(t.kind, TokenKind::StringLit(_)))
                        || (kw == "timestamp"
                            && self.peek_at(1).is_some_and(|t| t.is_keyword("with") || t.is_keyword("without")))) =>
            {
                let kw = kw.clone();
                self.advance();
                let target = if kw == "timestamp" && self.peek().is_keyword("with") {
                    self.advance();
                    self.expect_keyword("time")?;
                    self.expect_keyword("zone")?;
                    SqlType::TimestampTz
                } else if kw == "timestamp" && self.peek().is_keyword("without") {
                    self.advance();
                    self.expect_keyword("time")?;
                    self.expect_keyword("zone")?;
                    SqlType::Timestamp
                } else {
                    match kw.as_str() {
                        "date" => SqlType::Date,
                        "time" => SqlType::Time,
                        "timestamp" => SqlType::Timestamp,
                        "timestamptz" => SqlType::TimestampTz,
                        _ => unreachable!(),
                    }
                };
                let lit_tok = self.expect(|k| matches!(k, TokenKind::StringLit(_)), "expected temporal string literal")?;
                let TokenKind::StringLit(text) = lit_tok.kind else { unreachable!() };
                let span = Span::new(tok.span.start, lit_tok.span.end);
                Ok(Expr::Cast {
                    expr: Box::new(Expr::StringLiteral { value: text, span: lit_tok.span }),
                    target,
                    time_precision: None,
                    span,
                })
            }
            TokenKind::Ident(kw) if kw == "array" && self.peek_at(1).is_some_and(|t| matches!(t.kind, TokenKind::LBracket)) => {
                self.advance();
                self.advance(); // '['
                let mut items = Vec::new();
                if !matches!(self.peek().kind, TokenKind::RBracket) {
                    loop {
                        items.push(self.parse_expr()?);
                        if matches!(self.peek().kind, TokenKind::Comma) { self.advance(); } else { break; }
                    }
                }
                let rb = self.expect(|k| matches!(k, TokenKind::RBracket), "expected ']' after ARRAY elements")?;
                Ok(Expr::ArrayLiteral { items, span: Span::new(tok.span.start, rb.span.end) })
            }
            TokenKind::Ident(kw) if kw == "row" && self.peek_at(1).is_some_and(|t| matches!(t.kind, TokenKind::LParen)) => {
                self.advance();
                self.advance(); // '('
                let mut items = Vec::new();
                if !matches!(self.peek().kind, TokenKind::RParen) {
                    loop {
                        items.push(self.parse_expr()?);
                        if matches!(self.peek().kind, TokenKind::Comma) { self.advance(); } else { break; }
                    }
                }
                let rp = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after ROW")?;
                Ok(Expr::Row { items, span: Span::new(tok.span.start, rp.span.end) })
            }
            TokenKind::Ident(kw) if kw == "json_value" && self.peek_at(1).is_some_and(|t| matches!(t.kind, TokenKind::LParen)) => {
                self.advance();
                self.advance(); // '('
                let doc = self.parse_expr()?;
                self.expect(|k| matches!(k, TokenKind::Comma), "expected ',' in JSON_VALUE")?;
                let path = self.parse_expr()?;
                let returning = if self.peek().is_keyword("returning") {
                    self.advance();
                    let (ty, _, _) = self.parse_type_name()?;
                    ty
                } else {
                    SqlType::Varchar
                };
                let rp = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after JSON_VALUE")?;
                Ok(Expr::JsonValue {
                    doc: Box::new(doc),
                    path: Box::new(path),
                    returning,
                    span: Span::new(tok.span.start, rp.span.end),
                })
            }
            // Aggregate or scalar function call
            TokenKind::Ident(name)
                if self.peek_at(1).is_some_and(|t| matches!(t.kind, TokenKind::LParen)) =>
            {
                let name = name.clone();
                self.advance();
                self.advance(); // '('
                let is_agg = matches!(
                    name.as_str(),
                    "count" | "sum" | "avg" | "min" | "max"
                        | "var_samp" | "var_pop" | "stddev_samp" | "stddev_pop"
                        | "regr_slope" | "regr_intercept" | "string_agg"
                        | "percentile_disc" | "percentile_cont"
                );
                if is_agg {
                    let mut star = false;
                    let mut distinct = false;
                    let mut args = Vec::new();
                    let mut agg_order_by = Vec::new();
                    if matches!(self.peek().kind, TokenKind::Star) {
                        if name != "count" {
                            return Err(self.err(
                                SqlErrorCode::SyntaxError,
                                format!("'{name}(*)' is not permitted"),
                                self.peek().span,
                            ));
                        }
                        self.advance();
                        star = true;
                    } else if !matches!(self.peek().kind, TokenKind::RParen) {
                        if self.peek().is_keyword("distinct") {
                            self.advance();
                            distinct = true;
                            if matches!(self.peek().kind, TokenKind::Star) {
                                return Err(self.err(
                                    SqlErrorCode::SyntaxError,
                                    "DISTINCT * is not permitted",
                                    self.peek().span,
                                ));
                            }
                        } else if self.peek().is_keyword("all") {
                            self.advance();
                        }
                        self.enter_depth(tok.span)?;
                        loop {
                            args.push(self.parse_expr()?);
                            if matches!(self.peek().kind, TokenKind::Comma) {
                                self.advance();
                            } else {
                                break;
                            }
                        }
                        if self.peek().is_keyword("order") {
                            agg_order_by = self.parse_order_by()?;
                        }
                        self.leave_depth();
                    }
                    let rp = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after aggregate arguments")?;
                    let mut end = rp.span.end;
                    let within_group = if self.peek().is_keyword("within") {
                        self.advance();
                        self.expect_keyword("group")?;
                        self.expect(|k| matches!(k, TokenKind::LParen), "expected '(' after WITHIN GROUP")?;
                        let ob = self.parse_order_by()?;
                        end = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after WITHIN GROUP")?.span.end;
                        ob
                    } else {
                        Vec::new()
                    };
                    let filter = if self.peek().is_keyword("filter") {
                        self.advance();
                        self.expect(|k| matches!(k, TokenKind::LParen), "expected '(' after FILTER")?;
                        self.expect_keyword("where")?;
                        let pred = self.parse_expr()?;
                        end = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after FILTER WHERE")?.span.end;
                        Some(Box::new(pred))
                    } else {
                        None
                    };
                    if self.peek().is_keyword("over") {
                        let (over, over_end) = self.parse_over_clause()?;
                        return Ok(Expr::WindowCall {
                            name,
                            star,
                            distinct,
                            ignore_nulls: false,
                            args,
                            filter,
                            over,
                            span: Span::new(tok.span.start, over_end),
                        });
                    }
                    return Ok(Expr::Aggregate {
                        name,
                        star,
                        distinct,
                        args,
                        order_by: agg_order_by,
                        within_group,
                        filter,
                        span: Span::new(tok.span.start, end),
                    });
                }
                self.enter_depth(tok.span)?;
                let mut args = Vec::new();
                if name == "substring" && !matches!(self.peek().kind, TokenKind::RParen) {
                    let first = self.parse_expr()?;
                    args.push(first);
                    if self.peek().is_keyword("from") {
                        self.advance();
                        args.push(self.parse_expr()?);
                        if self.peek().is_keyword("for") {
                            self.advance();
                            args.push(self.parse_expr()?);
                        }
                    } else if matches!(self.peek().kind, TokenKind::Comma) {
                        while matches!(self.peek().kind, TokenKind::Comma) {
                            self.advance();
                            args.push(self.parse_expr()?);
                        }
                    }
                } else if !matches!(self.peek().kind, TokenKind::RParen) {
                    loop {
                        args.push(self.parse_expr()?);
                        if matches!(self.peek().kind, TokenKind::Comma) {
                            self.advance();
                        } else {
                            break;
                        }
                    }
                }
                self.leave_depth();
                let rp = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after arguments")?;
                let mut end = rp.span.end;
                let mut ignore_nulls = false;
                if (self.peek().is_keyword("ignore") || self.peek().is_keyword("respect"))
                    && self.peek_at(1).is_some_and(|t| t.is_keyword("nulls"))
                {
                    ignore_nulls = self.advance().is_keyword("ignore");
                    end = self.advance().span.end;
                }
                if self.peek().is_keyword("within") {
                    self.advance();
                    self.expect_keyword("group")?;
                    self.expect(|k| matches!(k, TokenKind::LParen), "expected '(' after WITHIN GROUP")?;
                    let within_group = self.parse_order_by()?;
                    end = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after WITHIN GROUP")?.span.end;
                    return Ok(Expr::Aggregate {
                        name,
                        star: false,
                        distinct: false,
                        args,
                        order_by: Vec::new(),
                        within_group,
                        filter: None,
                        span: Span::new(tok.span.start, end),
                    });
                }
                if self.peek().is_keyword("over") {
                    let (over, over_end) = self.parse_over_clause()?;
                    return Ok(Expr::WindowCall {
                        name,
                        star: false,
                        distinct: false,
                        ignore_nulls,
                        args,
                        filter: None,
                        over,
                        span: Span::new(tok.span.start, over_end),
                    });
                }
                Ok(Expr::FunctionCall {
                    name,
                    args,
                    span: Span::new(tok.span.start, end),
                })
            }
            TokenKind::Ident(_) | TokenKind::QuotedIdent(_) => {
                let mut parts = vec![self.parse_ident("expected column name")?];
                while matches!(self.peek().kind, TokenKind::Dot) {
                    self.advance();
                    parts.push(self.parse_ident("expected column name after '.'")?);
                    if parts.len() > 4 {
                        let last = parts.last().unwrap().span;
                        return Err(self.err(
                            SqlErrorCode::SyntaxError,
                            "column name cannot have more than four qualifiers",
                            last,
                        ));
                    }
                }
                let span = Span::new(parts[0].span.start, parts.last().unwrap().span.end);
                Ok(Expr::Column { parts, span })
            }
            _ => Err(self.err(SqlErrorCode::SyntaxError, "syntax error in expression", tok.span)),
        }
    }

    fn parse_case(&mut self) -> Result<Expr, SqlError> {
        let start_tok = self.advance();
        self.enter_depth(start_tok.span)?;
        let operand = if !self.peek().is_keyword("when") {
            Some(Box::new(self.parse_expr()?))
        } else {
            None
        };
        let mut whens = Vec::new();
        while self.peek().is_keyword("when") {
            self.advance();
            let cond = self.parse_expr()?;
            self.expect_keyword("then")?;
            let result = self.parse_expr()?;
            whens.push((cond, result));
        }
        if whens.is_empty() {
            return Err(self.err(SqlErrorCode::SyntaxError, "CASE requires at least one WHEN", self.peek().span));
        }
        let else_expr = if self.peek().is_keyword("else") {
            self.advance();
            Some(Box::new(self.parse_expr()?))
        } else {
            None
        };
        let end_tok = self.expect_keyword("end")?;
        self.leave_depth();
        Ok(Expr::Case {
            operand,
            whens,
            else_expr,
            span: Span::new(start_tok.span.start, end_tok.span.end),
        })
    }

    fn parse_over_clause(&mut self) -> Result<(WindowRef, usize), SqlError> {
        self.expect_keyword("over")?;
        if matches!(self.peek().kind, TokenKind::LParen) {
            let spec = self.parse_window_spec()?;
            let end = spec.span.end;
            Ok((WindowRef::Inline(spec), end))
        } else {
            let name = self.parse_ident("expected window name or '(' after OVER")?;
            let end = name.span.end;
            Ok((WindowRef::Named(name), end))
        }
    }

    fn parse_window_spec(&mut self) -> Result<WindowSpec, SqlError> {
        let lp = self.expect(|k| matches!(k, TokenKind::LParen), "expected '(' for window specification")?;
        let base_name = if !matches!(self.peek().kind, TokenKind::RParen)
            && !self.peek().is_keyword("partition")
            && !self.peek().is_keyword("order")
            && !self.peek().is_keyword("rows")
            && !self.peek().is_keyword("range")
            && !self.peek().is_keyword("groups")
        {
            Some(self.parse_ident("expected base window name")?)
        } else {
            None
        };

        let partition_by = if self.peek().is_keyword("partition") {
            self.advance();
            self.expect_keyword("by")?;
            let mut exprs = Vec::new();
            loop {
                exprs.push(self.parse_expr()?);
                if matches!(self.peek().kind, TokenKind::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
            exprs
        } else {
            Vec::new()
        };

        let order_by = self.parse_order_by()?;

        let frame = if self.peek().is_keyword("rows")
            || self.peek().is_keyword("range")
            || self.peek().is_keyword("groups")
        {
            Some(self.parse_window_frame()?)
        } else {
            None
        };

        let rp = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after window specification")?;
        Ok(WindowSpec {
            base_name,
            partition_by,
            order_by,
            frame,
            span: Span::new(lp.span.start, rp.span.end),
        })
    }

    fn parse_window_frame(&mut self) -> Result<WindowFrame, SqlError> {
        let unit_tok = self.advance();
        let units = if unit_tok.is_keyword("rows") {
            FrameUnits::Rows
        } else if unit_tok.is_keyword("range") {
            FrameUnits::Range
        } else {
            FrameUnits::Groups
        };
        let (start, end) = if self.peek().is_keyword("between") {
            self.advance();
            let s = self.parse_frame_bound()?;
            self.expect_keyword("and")?;
            let e = self.parse_frame_bound()?;
            (s, e)
        } else {
            let s = self.parse_frame_bound()?;
            (s, FrameBound::CurrentRow)
        };
        let exclude = if self.peek().is_keyword("exclude") {
            self.advance();
            if self.peek().is_keyword("current") {
                self.advance();
                self.expect_keyword("row")?;
                FrameExclude::CurrentRow
            } else if self.peek().is_keyword("group") {
                self.advance();
                FrameExclude::Group
            } else if self.peek().is_keyword("ties") {
                self.advance();
                FrameExclude::Ties
            } else if self.peek().is_keyword("no") {
                self.advance();
                self.expect_keyword("others")?;
                FrameExclude::NoOthers
            } else {
                return Err(self.err(
                    SqlErrorCode::SyntaxError,
                    "expected CURRENT ROW, GROUP, TIES, or NO OTHERS after EXCLUDE",
                    self.peek().span,
                ));
            }
        } else {
            FrameExclude::NoOthers
        };
        let end_pos = self.tokens[self.pos.saturating_sub(1)].span.end;
        Ok(WindowFrame {
            units,
            start,
            end,
            exclude,
            span: Span::new(unit_tok.span.start, end_pos),
        })
    }

    fn parse_frame_bound(&mut self) -> Result<FrameBound, SqlError> {
        if self.peek().is_keyword("unbounded") {
            self.advance();
            if self.peek().is_keyword("preceding") {
                self.advance();
                Ok(FrameBound::UnboundedPreceding)
            } else if self.peek().is_keyword("following") {
                self.advance();
                Ok(FrameBound::UnboundedFollowing)
            } else {
                Err(self.err(SqlErrorCode::SyntaxError, "expected PRECEDING or FOLLOWING after UNBOUNDED", self.peek().span))
            }
        } else if self.peek().is_keyword("current") {
            self.advance();
            self.expect_keyword("row")?;
            Ok(FrameBound::CurrentRow)
        } else {
            let expr = self.parse_additive()?;
            if self.peek().is_keyword("preceding") {
                self.advance();
                Ok(FrameBound::Preceding(Box::new(expr)))
            } else if self.peek().is_keyword("following") {
                self.advance();
                Ok(FrameBound::Following(Box::new(expr)))
            } else {
                Err(self.err(SqlErrorCode::SyntaxError, "expected PRECEDING or FOLLOWING after frame offset", self.peek().span))
            }
        }
    }

    fn parse_cast(&mut self) -> Result<Expr, SqlError> {
        let start_tok = self.advance();
        self.expect(|k| matches!(k, TokenKind::LParen), "expected '(' after CAST")?;
        let expr = self.parse_expr()?;
        self.expect_keyword("as")?;
        let (target, time_precision, _) = self.parse_type_name()?;
        let rp = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after CAST type")?;
        Ok(Expr::Cast {
            expr: Box::new(expr),
            target,
            time_precision,
            span: Span::new(start_tok.span.start, rp.span.end),
        })
    }

    fn parse_extract(&mut self) -> Result<Expr, SqlError> {
        let start_tok = self.advance();
        self.expect(|k| matches!(k, TokenKind::LParen), "expected '(' after EXTRACT")?;
        let field_tok = self.advance();
        let TokenKind::Ident(field) = field_tok.kind else {
            return Err(self.err(SqlErrorCode::SyntaxError, "expected EXTRACT field name", field_tok.span));
        };
        self.expect_keyword("from")?;
        let expr = self.parse_expr()?;
        let rp = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after EXTRACT")?;
        Ok(Expr::Extract {
            field,
            expr: Box::new(expr),
            span: Span::new(start_tok.span.start, rp.span.end),
        })
    }

    fn parse_coalesce(&mut self) -> Result<Expr, SqlError> {
        let start_tok = self.advance();
        self.expect(|k| matches!(k, TokenKind::LParen), "expected '(' after COALESCE")?;
        let mut args = Vec::new();
        if matches!(self.peek().kind, TokenKind::RParen) {
            return Err(self.err(SqlErrorCode::SyntaxError, "COALESCE requires at least one argument", self.peek().span));
        }
        loop {
            args.push(self.parse_expr()?);
            if matches!(self.peek().kind, TokenKind::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        let rp = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after COALESCE")?;
        Ok(Expr::Coalesce {
            args,
            span: Span::new(start_tok.span.start, rp.span.end),
        })
    }

    fn parse_nullif(&mut self) -> Result<Expr, SqlError> {
        let start_tok = self.advance();
        self.expect(|k| matches!(k, TokenKind::LParen), "expected '(' after NULLIF")?;
        let left = self.parse_expr()?;
        self.expect(|k| matches!(k, TokenKind::Comma), "expected ',' in NULLIF")?;
        let right = self.parse_expr()?;
        let rp = self.expect(|k| matches!(k, TokenKind::RParen), "expected ')' after NULLIF")?;
        Ok(Expr::NullIf {
            left: Box::new(left),
            right: Box::new(right),
            span: Span::new(start_tok.span.start, rp.span.end),
        })
    }

    fn parse_ident(&mut self, msg: &str) -> Result<Ident, SqlError> {
        let tok = self.advance();
        match tok.kind {
            TokenKind::Ident(s) => {
                if RESERVED_KEYWORDS.contains(&s.as_str()) {
                    return Err(self.err(
                        SqlErrorCode::SyntaxError,
                        format!("reserved keyword '{s}' cannot be used unquoted as an identifier"),
                        tok.span,
                    ));
                }
                Ok(Ident { value: s, quoted: false, span: tok.span })
            }
            TokenKind::QuotedIdent(s) => Ok(Ident { value: s, quoted: true, span: tok.span }),
            _ => Err(self.err(SqlErrorCode::SyntaxError, msg, tok.span)),
        }
    }

    fn parse_alias_ident(&mut self) -> Result<Ident, SqlError> {
        self.parse_ident("expected alias identifier")
    }
}

pub(super) fn column_type(source: &str) -> Result<SqlType, SqlError> {
    let mut parser = Parser { source, tokens: tokenize(source)?, pos: 0, depth: 0 };
    let (ty, _, _) = parser.parse_type_name()?;
    if parser.peek().kind != TokenKind::Eof {
        return Err(parser.err(SqlErrorCode::SyntaxError, "unexpected token in column type", parser.peek().span));
    }
    Ok(ty)
}
