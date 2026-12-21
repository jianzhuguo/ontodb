// Copyright (c) 2026 Guo Jianzhu (郭建筑)
// Licensed under the Apache License, Version 2.0.
// See LICENSE for details.
//! SQL parser with semantic extensions for OntoDB.
//!
//! Supports standard SQL (SELECT, INSERT, UPDATE, DELETE)
//! plus OntoDB extensions:
//! - CREATE ONTOLOGY
//! - MATCH (p: ClassName) - semantic class-based queries

use crate::parser_util::{
    ends_with_ignore_ascii_case, find_ignore_ascii_case, safe_slice, safe_slice_from,
    starts_with_ignore_ascii_case,
};
use onto_core::{CoreError, Result};
use onto_ontology::{Literal as OntoLiteral, Restriction};
use serde::{Deserialize, Serialize};

/// Case-insensitive (ASCII) version of `find_unquoted`.
/// Searches for `needle` in `haystack` while skipping quoted strings,
/// using ASCII case-insensitive matching. Returns the byte offset of
/// the first unquoted match, or None.
fn find_unquoted_ignore_ascii_case(haystack: &str, needle: &str) -> Option<usize> {
    let needle_upper: Vec<u8> = needle.bytes().map(|b| b.to_ascii_uppercase()).collect();
    let nlen = needle_upper.len();
    if nlen == 0 || haystack.len() < nlen {
        return None;
    }
    let hay_bytes = haystack.as_bytes();
    let mut in_quote: Option<u8> = None;
    let mut i = 0;
    while i + nlen <= hay_bytes.len() {
        let c = hay_bytes[i];
        if let Some(q) = in_quote {
            if c == q {
                // SQL-92: '' inside single-quoted string is an escaped quote
                if q == b'\'' && i + 1 < hay_bytes.len() && hay_bytes[i + 1] == b'\'' {
                    i += 1;
                } else {
                    in_quote = None;
                }
            }
        } else if c == b'\'' || c == b'"' {
            in_quote = Some(c);
        } else {
            let mut matched = true;
            for j in 0..nlen {
                if hay_bytes[i + j].to_ascii_uppercase() != needle_upper[j] {
                    matched = false;
                    break;
                }
            }
            if matched {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// End offset of the first conjunct of a WHERE clause: the index of the first
/// top-level (not inside quotes or parens) ` AND ` / ` OR `, or `input.len()`.
///
/// Operator detection (IS NULL / LIKE / BETWEEN / IN) takes everything to the
/// LEFT of the operator as the column name. Without this bound,
/// `smiles NOT LIKE '%.%' AND fp IS NULL` finds the ` IS ` of the *second*
/// conjunct and takes the whole `smiles NOT LIKE '%.%' AND fp` as a column
/// name — which matches nothing and, for `IS NULL`, is treated as "missing
/// field == NULL" and therefore matches every row.
fn first_atom_end(input: &str) -> usize {
    let bytes = input.as_bytes();
    let n = bytes.len();
    let mut in_quote: Option<u8> = None;
    let mut depth = 0i32;
    let mut i = 0;
    while i < n {
        let c = bytes[i];
        if let Some(q) = in_quote {
            if c == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        if c == b'\'' || c == b'"' {
            in_quote = Some(c);
            i += 1;
            continue;
        }
        if c == b'(' {
            depth += 1;
            i += 1;
            continue;
        }
        if c == b')' {
            depth -= 1;
            i += 1;
            continue;
        }
        if depth == 0 {
            for sep in [" AND ", " OR "] {
                let sb = sep.as_bytes();
                if i + sb.len() <= n {
                    let mut matched = true;
                    for j in 0..sb.len() {
                        if bytes[i + j].to_ascii_uppercase() != sb[j].to_ascii_uppercase() {
                            matched = false;
                            break;
                        }
                    }
                    if matched {
                        return i;
                    }
                }
            }
        }
        i += 1;
    }
    n
}

/// Like [`find_unquoted_ignore_ascii_case`] but only searches the first
/// conjunct. See [`first_atom_end`].
fn find_op_in_first_atom(haystack: &str, needle: &str) -> Option<usize> {
    let end = first_atom_end(haystack);
    find_unquoted_ignore_ascii_case(&haystack[..end], needle)
}

/// File format for IMPORT command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImportFormat {
    Csv,
    Json,
}

/// A parsed query in AST form.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum QueryAst {
    /// CREATE ONTOLOGY <name> (...)
    CreateOntology { sql: String },

    /// INSERT INTO <class> (...) VALUES (...)
    Insert {
        class: String,
        columns: Vec<String>,
        values: Vec<LiteralValue>,
    },

    /// INSERT INTO <class> (...) VALUES (...), (...), ... (batch insert)
    BatchInsert {
        class: String,
        columns: Vec<String>,
        rows: Vec<Vec<LiteralValue>>,
    },

    /// INSERT INTO <class> (...) VALUES (...), (...), ... ON CONFLICT DO UPDATE SET ... (batch upsert)
    BatchUpsert {
        class: String,
        columns: Vec<String>,
        rows: Vec<Vec<LiteralValue>>,
        conflict_column: String,
        assignments: Vec<(String, LiteralValue)>,
    },

    /// INSERT INTO <class> (...) SELECT ... (insert from query)
    InsertSelect {
        class: String,
        columns: Vec<String>,
        query: Box<QueryAst>,
    },

    /// INSERT INTO <class> (...) VALUES (...) ON CONFLICT DO UPDATE SET ...
    Upsert {
        class: String,
        columns: Vec<String>,
        values: Vec<LiteralValue>,
        conflict_column: String,
        assignments: Vec<(String, LiteralValue)>,
    },

    /// IMPORT INTO <class> FROM CSV/JSON '<file_path>'
    Import {
        class: String,
        file_path: String,
        format: ImportFormat,
    },

    /// COPY <class> FROM '<file_path>' (FORMAT CSV|JSON)
    /// Direct bulk load without transaction — fastest path for initial data loading.
    Copy {
        class: String,
        file_path: String,
        format: ImportFormat,
    },

    /// BEGIN [TRANSACTION]
    Begin,
    /// COMMIT [TRANSACTION]
    Commit,
    /// ROLLBACK [TRANSACTION]
    Rollback,

    /// SELECT [DISTINCT] ... FROM <class> [JOIN ...] [WHERE ...] [GROUP BY ...] [HAVING ...] [ORDER BY ...] [LIMIT ... [OFFSET ...]]
    Select {
        distinct: bool,
        columns: SelectColumns,
        from: String,
        from_alias: Option<String>,
        joins: Vec<JoinClause>,
        filter: Option<FilterExpr>,
        group_by: Option<GroupByClause>,
        having: Option<FilterExpr>,
        order_by: Vec<OrderBy>,
        limit: Option<usize>,
        offset: Option<usize>,
    },

    /// UPDATE <class> SET ... WHERE ... [LIMIT n]
    Update {
        class: String,
        assignments: Vec<(String, LiteralValue)>,
        filter: Option<FilterExpr>,
        limit: Option<usize>,
    },

    /// DELETE FROM <class> [WHERE ...]
    Delete {
        class: String,
        filter: Option<FilterExpr>,
    },

    /// MATCH (<var>: <Class>) [WHERE ...] RETURN ...
    Match {
        variable: String,
        class: String,
        filter: Option<FilterExpr>,
        returns: Vec<String>,
    },

    /// <query1> UNION [ALL] <query2>
    Union {
        left: Box<QueryAst>,
        right: Box<QueryAst>,
        all: bool, // true = UNION ALL (keep duplicates), false = UNION (distinct)
    },

    /// CREATE INDEX <name> ON <class> (<column>)
    CreateIndex { class: String, column: String },
    /// CREATE NGRAM INDEX ON <class> (<column>) — CJK substring search index
    CreateNgramIndex { class: String, column: String },

    /// CREATE INDEX ON <class> (<col1>, <col2>, ...) - Composite index
    CreateCompositeIndex { class: String, columns: Vec<String> },

    /// DROP INDEX <name> ON <class> (<column>)
    DropIndex { class: String, column: String },

    /// VACUUM TABLE <class> — remove tombstones and rewrite live entries
    VacuumTable { class: String },

    /// TRUNCATE TABLE <class> — delete all entries for a class efficiently
    TruncateTable { class: String },

    /// SHOW TABLE STATS <class> — display table statistics
    ShowTableStats { class: String },

    /// SHOW CLASSES / SHOW TABLES — list classes in the ontology
    ShowClasses,

    /// SHOW SCHEMAS — list namespaces
    ShowSchemas,

    /// DESCRIBE <class> / SHOW COLUMNS FROM <class> — class property schema
    Describe { class: String },

    /// CREATE VECTOR INDEX ON <class> (<column>) METRIC <metric> DIMENSION <dim>
    CreateVectorIndex {
        class: String,
        column: String,
        metric: String,
        dimension: usize,
        m: usize,
        ef_construction: usize,
        ef_search: usize,
    },

    /// DROP VECTOR INDEX ON <class> (<column>)
    DropVectorIndex { class: String, column: String },

    /// COMPACT VECTOR INDEX ON <class> (<column>) — in-place prune of
    /// deleted/stale HNSW nodes, then persist the compacted snapshot.
    CompactVectorIndex { class: String, column: String },

    /// VECTOR SEARCH ON <class> (<column>) QUERY [v1, v2, ...] TOP <k> [WHERE ...]
    VectorSearch {
        class: String,
        column: String,
        query_vector: Vec<f32>,
        top_k: usize,
        /// Optional ef_search override (recall/latency knob).
        ef_search: Option<usize>,
        filter: Option<FilterExpr>,
    },

    /// EXPLAIN <query> - Show execution plan without executing
    Explain { query: Box<QueryAst> },

    /// EXPLAIN REASONING <query> - Show ontology reasoning derivation chain
    ExplainReasoning { query: Box<QueryAst> },

    /// INFER <query> / SELECT ... INFER @onto(scope=...) - run ontology
    /// reasoning scoped by the inner query. `materialize` returns inferred
    /// triples as rows; otherwise the inner query's rows are augmented with
    /// `__types__` / `__inferred__` columns.
    Infer {
        query: Box<QueryAst>,
        scope: String,
        rules: Vec<String>,
        materialize: bool,
    },

    /// WITH <cte_name> AS (<query>) <main_query> - Common Table Expression
    With {
        ctes: Vec<CteDefinition>,
        query: Box<QueryAst>,
        recursive: bool,
    },

    /// CREATE MATERIALIZED VIEW <name> AS <query> - Materialized View
    CreateMaterializedView { name: String, query: Box<QueryAst> },

    /// DROP MATERIALIZED VIEW <name>
    DropMaterializedView { name: String },

    /// REFRESH MATERIALIZED VIEW <name>
    RefreshMaterializedView { name: String },

    /// ANALYZE <table> - Collect table statistics for query optimization
    Analyze { table: String },

    // ── Graph Queries ────────────────────────────────────────────────
    /// CREATE VERTEX TABLE <name> (properties...)
    CreateVertexTable {
        name: String,
        columns: Vec<ColumnDef>,
    },

    /// CREATE EDGE TABLE <name> (from_table, to_table, properties...)
    CreateEdgeTable {
        name: String,
        from_table: String,
        to_table: String,
        columns: Vec<ColumnDef>,
    },

    /// INSERT VERTEX INTO <table> (id, properties...) VALUES (...)
    InsertVertex {
        table: String,
        id: String,
        labels: Vec<String>,
        properties: Vec<(String, LiteralValue)>,
    },

    /// INSERT EDGE INTO <table> (id, from_id, to_id, properties...) VALUES (...)
    InsertEdge {
        table: String,
        id: String,
        from_id: String,
        to_id: String,
        label: String,
        properties: Vec<(String, LiteralValue)>,
    },

    /// GRAPH TRAVERSE FROM <start_id> [IN|OUT|BOTH] [LABEL <label>] [DEPTH <n>] [WHERE ...]
    GraphTraverse {
        start_id: String,
        direction: GraphDirection,
        edge_label: Option<String>,
        max_depth: usize,
        filter: Option<FilterExpr>,
    },

    /// GRAPH MATCH (<var>: <label>) -[<edge_var>: <edge_label>]-> (<var2>: <label2>) [WHERE ...] RETURN ...
    GraphMatch {
        pattern: GraphPattern,
        filter: Option<FilterExpr>,
        returns: Vec<String>,
    },

    /// GRAPH SHORTEST PATH FROM <id1> TO <id2> [MAX DEPTH <n>]
    GraphShortestPath {
        from_id: String,
        to_id: String,
        max_depth: usize,
    },

    /// GRAPH ANALYZE <algorithm> FROM <relation_type> [PARAMS ...]
    /// Supported algorithms: pagerank, connected_components, betweenness_centrality,
    /// degree_distribution, clustering_coefficient, subgraph_extraction
    GraphAnalyze {
        algorithm: String,
        relation_type: String,
        params: GraphAnalyzeParams,
    },

    /// SYSTEM ACTIVATE '<class>::<pk>' '<reason>' — Activate a live data entity
    SystemActivate { entity: String, reason: String },

    /// BACKUP TO '<path>' — Create a full snapshot backup
    Backup { path: String },

    /// RESTORE FROM '<path>' — Restore from a backup snapshot
    Restore { path: String },

    /// FLUSH — Flush MemTable to SSTable
    Flush,

    // ── Namespace management ──────────────────────────────────────
    /// CREATE NAMESPACE <name>
    CreateNamespace { name: String },

    /// DROP NAMESPACE <name>
    DropNamespace { name: String },

    /// USE NAMESPACE <name>
    UseNamespace { name: String },

    // ─── RBAC administration (M1, docs/RBAC权限模型详细设计.md §8) ─────────
    /// CREATE USER <id> [WITH PASSWORD '<pw>'] / CREATE SERVICE ACCOUNT <id>
    CreateUser {
        id: String,
        service_account: bool,
        password: Option<String>,
    },

    /// DROP USER <id>
    DropUser { id: String },

    /// ALTER USER <id> PASSWORD '<pw>' (bumps token epoch)
    AlterUserPassword { id: String, password: String },

    /// ROTATE TOKEN <principal> (bumps token epoch, mints a replacement)
    RotateToken { id: String },

    /// CREATE ROLE <name>
    CreateRole { name: String },

    /// DROP ROLE <name> (removes its grants and memberships)
    DropRole { name: String },

    /// GRANT ROLE <role> TO <principal>
    GrantRole { role: String, principal: String },

    /// REVOKE ROLE <role> FROM <principal>
    RevokeRole { role: String, principal: String },

    /// GRANT <READ|WRITE|DDL> ON NAMESPACE <ns> [ONLY] TO <role> [WITH GRANT OPTION]
    /// GRANT <READ|WRITE|DDL> ON CLASS <ns.cls>[(p1, p2)] [ONLY] TO <role> [WITH GRANT OPTION]
    /// `ONLY` stops `is_a` downward inheritance (design §7.1, M2).
    /// A property list narrows the grant to those columns (design §7.2);
    /// empty = whole object.
    /// `WITH GRANT OPTION` lets the grantee delegate this grant (design §5,
    /// T4.5).
    GrantPrivilege {
        action: onto_core::policy::Action,
        object: onto_core::policy::ObjectRef,
        role: String,
        only: bool,
        props: Vec<String>,
        with_grant_option: bool,
    },

    /// REVOKE <READ|WRITE|DDL> ON NAMESPACE <ns> [ONLY] FROM <role>
    /// REVOKE <READ|WRITE|DDL> ON CLASS <ns.cls>[(p1, p2)] [ONLY] FROM <role>
    /// Records an explicit deny (carve-out, design §7.1).
    RevokePrivilege {
        action: onto_core::policy::Action,
        object: onto_core::policy::ObjectRef,
        role: String,
        only: bool,
        props: Vec<String>,
    },

    /// SHOW ROLES
    ShowRoles,

    /// SHOW GRANTS [FOR <role>]
    ShowGrants { role: Option<String> },

    /// DROP ONTOLOGY <name>
    DropOntology { name: String },

    /// DROP PROPERTY <name> DOMAIN <class> — remove a property definition
    /// from the ontology that owns the class.
    DropOntologyProperty { name: String, domain: String },

    /// CREATE PROPERTY <name> DOMAIN <class> RANGE <type> [REQUIRED] [MULTI_VALUED]
    /// Adds a property definition to an existing ontology.
    CreateOntologyProperty {
        name: String,
        domain: String,
        range: String,
        required: bool,
        multi_valued: bool,
        inverse_of: Option<String>,
        is_functional: bool,
        is_symmetric: bool,
        is_transitive: bool,
    },

    /// ALTER PROPERTY <name> DOMAIN <class> [RANGE <type>] [REQUIRED]
    /// [CHARACTERISTICS] [FUNCTIONAL] [SYMMETRIC] [TRANSITIVE] [INVERSE OF <name>]
    /// Updates an existing property definition. RANGE and the modifiers are
    /// each optional, but at least one change must be present. Modifiers are
    /// additive: they set a characteristic / attach an inverse.
    AlterOntologyProperty {
        name: String,
        domain: String,
        range: Option<String>,
        required: bool,
        inverse_of: Option<String>,
        is_functional: bool,
        is_symmetric: bool,
        is_transitive: bool,
    },

    /// ALTER ONTOLOGY <name> ADD CLASS <class> [SUBCLASS OF <parent>]
    /// Adds a new class to an existing ontology at runtime.
    AlterOntologyAddClass {
        ontology: String,
        class: String,
        parent: Option<String>,
    },

    /// ALTER ONTOLOGY <name> ADD PROPERTY <prop> DOMAIN <class> RANGE <type>
    /// Adds a new property to an existing ontology at runtime.
    AlterOntologyAddProperty {
        ontology: String,
        property: String,
        domain: String,
        range: String,
    },

    /// ALTER CLASS <name> EXTENDS <parent>
    /// Updates a class's superclass in its ontology.
    AlterClassExtends {
        class_name: String,
        parent_name: String,
    },

    /// ALTER CLASS <name> DISJOINT WITH <other>
    /// Adds an owl:disjointWith axiom to an existing class.
    AlterClassDisjoint {
        class_name: String,
        disjoint_with: String,
    },

    /// ALTER CLASS <name> UNIQUE (col1, col2, ...)
    /// Adds a uniqueness constraint to an existing class.
    AlterClassUnique {
        class_name: String,
        columns: Vec<String>,
    },

    /// ALTER CLASS <name> RESTRICT <axiom>
    /// Axiom forms:
    ///   SOMEVALUESFROM <prop> <class> | ALLVALUESFROM <prop> <class>
    ///   | HASVALUE <prop> <literal> | MINCARDINALITY <prop> <n>
    ///   | MAXCARDINALITY <prop> <n> | EXACTCARDINALITY <prop> <n>
    AlterClassRestriction {
        class_name: String,
        restriction: Restriction,
    },

    /// CREATE RULE <name> AS '<rule_type_json>' [DESCRIPTION '<desc>'] [ENABLED|DISABLED]
    /// Upserts a STTRL spatio-temporal rule.
    CreateRule {
        name: String,
        rule_json: String,
        description: String,
        enabled: bool,
    },

    /// SHOW RULES — list all STTRL rules.
    ShowRules,

    /// DROP RULE <name> — remove a STTRL rule.
    DropRule {
        name: String,
    },

    /// EVALUATE ENTITY '<id>' AT <lon>, <lat>, <ts>
    /// Evaluate all enabled rules against a spatio-temporal event.
    EvaluateRules {
        entity_id: String,
        lon: f64,
        lat: f64,
        timestamp: i64,
    },
}

/// Column definition for CREATE TABLE.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColumnDef {
    pub name: String,
    pub col_type: String,
    pub required: bool,
}

/// Graph traversal direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GraphDirection {
    Out,
    In,
    Both,
}

/// Parameters for GRAPH ANALYZE queries.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GraphAnalyzeParams {
    /// PageRank damping factor (default: 0.85)
    pub damping_factor: Option<f64>,
    /// Maximum iterations for iterative algorithms (default: 100)
    pub max_iterations: Option<usize>,
    /// Convergence tolerance (default: 1e-6)
    pub tolerance: Option<f64>,
    /// Maximum depth for traversal-based algorithms (default: 5)
    pub max_depth: Option<usize>,
    /// Vertex labels for subgraph extraction
    pub vertex_labels: Option<Vec<String>>,
}

/// Graph pattern for MATCH queries.
#[derive(Debug, Clone, Serialize, Deserialize)]

pub struct GraphPattern {
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
}

/// A node in a graph pattern.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphNode {
    pub variable: String,
    pub label: Option<String>,
}

/// An edge in a graph pattern.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphEdge {
    pub variable: Option<String>,
    pub label: Option<String>,
    pub from: String,
    pub to: String,
    pub direction: GraphDirection,
}

/// READ < INFER < WRITE < DDL, for compound statements whose branches disagree.
fn action_max(
    a: onto_core::policy::Action,
    b: onto_core::policy::Action,
) -> onto_core::policy::Action {
    use onto_core::policy::Action;
    match (a, b) {
        (Action::Ddl, _) | (_, Action::Ddl) => Action::Ddl,
        (Action::Write, _) | (_, Action::Write) => Action::Write,
        (Action::Infer, _) | (_, Action::Infer) => Action::Infer,
        _ => Action::Read,
    }
}

impl QueryAst {
    /// Rewrites every class/table name through `f` — used by the executor to
    /// stamp bare class names with the session namespace. Recurses into
    /// sub-queries (UNION / WITH / INSERT...SELECT / EXPLAIN / MV create).
    pub fn map_class_names(&mut self, f: &mut impl FnMut(&str) -> String) {
        use QueryAst::*;
        match self {
            Insert { class, .. }
            | BatchInsert { class, .. }
            | BatchUpsert { class, .. }
            | Upsert { class, .. }
            | Import { class, .. }
            | Copy { class, .. }
            | Update { class, .. }
            | Delete { class, .. }
            | Match { class, .. }
            | CreateIndex { class, .. }
            | CreateNgramIndex { class, .. }
            | CreateCompositeIndex { class, .. }
            | DropIndex { class, .. }
            | VacuumTable { class, .. }
            | TruncateTable { class, .. }
            | ShowTableStats { class, .. }
            | Describe { class, .. }
            | CreateVectorIndex { class, .. }
            | DropVectorIndex { class, .. }
            | CompactVectorIndex { class, .. }
            | VectorSearch { class, .. } => {
                *class = f(class);
            }
            CreateOntologyProperty { domain, .. } | AlterOntologyProperty { domain, .. } => {
                *domain = f(domain);
            }
            AlterClassDisjoint {
                class_name,
                disjoint_with,
            } => {
                *class_name = f(class_name);
                *disjoint_with = f(disjoint_with);
            }
            AlterClassUnique { class_name, .. }
            | AlterClassRestriction { class_name, .. }
            | AlterClassExtends { class_name, .. } => {
                *class_name = f(class_name);
            }
            InsertSelect { class, query, .. } => {
                *class = f(class);
                query.map_class_names(f);
            }
            Select { from, joins, .. } => {
                *from = f(from);
                for j in joins.iter_mut() {
                    j.table = f(&j.table);
                }
            }
            Analyze { table } => {
                *table = f(table);
            }
            Union { left, right, .. } => {
                left.map_class_names(f);
                right.map_class_names(f);
            }
            Explain { query } | ExplainReasoning { query } | Infer { query, .. } => {
                query.map_class_names(f);
            }
            CreateMaterializedView { query, .. } => {
                query.map_class_names(f);
            }
            With { ctes, query, .. } => {
                for cte in ctes.iter_mut() {
                    cte.query.map_class_names(f);
                }
                query.map_class_names(f);
            }
            _ => {}
        }
    }

    /// The authorization action this statement performs on its target
    /// classes/namespaces (RBAC M1, docs/RBAC权限模型详细设计.md §5/§10).
    /// `None` = policy-plane or session/ops statement that touches no data
    /// object (gated elsewhere, e.g. policy DDL by `is_admin`).
    /// Exhaustive on purpose: a new variant must pick its action here.
    pub fn required_action(&self) -> Option<onto_core::policy::Action> {
        use onto_core::policy::Action;
        use QueryAst as A;
        match self {
            // Reads
            A::Select { .. }
            | A::Match { .. }
            | A::VectorSearch { .. }
            | A::Explain { .. }
            | A::ExplainReasoning { .. }
            | A::ShowTableStats { .. }
            | A::ShowClasses
            | A::ShowSchemas
            | A::Describe { .. }
            | A::GraphTraverse { .. }
            | A::GraphMatch { .. }
            | A::GraphShortestPath { .. }
            | A::GraphAnalyze { .. } => Some(Action::Read),
            // Inference: consuming derived facts / running the infer surface
            // is its own capability (design §7.3); premise clearance is
            // adjudicated per output fact by `check_derived_read`.
            A::Infer { .. } => Some(Action::Infer),
            // Writes (DML + stats/matview refresh)
            A::Insert { .. }
            | A::BatchInsert { .. }
            | A::BatchUpsert { .. }
            | A::InsertSelect { .. }
            | A::Upsert { .. }
            | A::Update { .. }
            | A::Delete { .. }
            | A::Import { .. }
            | A::Copy { .. }
            | A::TruncateTable { .. }
            | A::InsertVertex { .. }
            | A::InsertEdge { .. }
            | A::Analyze { .. }
            | A::RefreshMaterializedView { .. } => Some(Action::Write),
            // Compound SELECTs: the strongest action of their branches, so a
            // pure read UNION/WITH stays readable with just a READ grant.
            A::Union { left, right, .. } => match (left.required_action(), right.required_action())
            {
                (Some(x), Some(y)) => Some(action_max(x, y)),
                (x, y) => x.or(y),
            },
            A::With { ctes, query, .. } => ctes
                .iter()
                .map(|cte| cte.query.required_action())
                .chain(std::iter::once(query.required_action()))
                .flatten()
                .reduce(action_max),
            // DDL (schema/catalog). USE is a namespace *entry* (design §5:
            // DDL covers CREATE/ALTER/DROP only) and is checked as READ on
            // the namespace below.
            A::CreateOntology { .. }
            | A::DropOntology { .. }
            | A::CreateIndex { .. }
            | A::CreateNgramIndex { .. }
            | A::CreateCompositeIndex { .. }
            | A::DropIndex { .. }
            | A::CreateVectorIndex { .. }
            | A::DropVectorIndex { .. }
            | A::CompactVectorIndex { .. }
            | A::CreateMaterializedView { .. }
            | A::DropMaterializedView { .. }
            | A::VacuumTable { .. }
            | A::CreateVertexTable { .. }
            | A::CreateEdgeTable { .. }
            | A::CreateNamespace { .. }
            | A::DropNamespace { .. }
            | A::DropOntologyProperty { .. }
            | A::CreateOntologyProperty { .. }
            | A::AlterOntologyProperty { .. }
            | A::AlterOntologyAddClass { .. }
            | A::AlterOntologyAddProperty { .. }
            | A::AlterClassExtends { .. }
            | A::AlterClassDisjoint { .. }
            | A::AlterClassUnique { .. }
            | A::AlterClassRestriction { .. }
            | A::SystemActivate { .. } => Some(Action::Ddl),
            // Namespace entry: READ on the namespace (also gates the
            // class-list metadata that follows a switch).
            A::UseNamespace { .. } => Some(Action::Read),
            // Policy plane + transaction/ops controls: no data object access.
            A::Begin
            | A::Commit
            | A::Rollback
            | A::Backup { .. }
            | A::Restore { .. }
            | A::Flush
            | A::CreateUser { .. }
            | A::DropUser { .. }
            | A::AlterUserPassword { .. }
            | A::RotateToken { .. }
            | A::CreateRole { .. }
            | A::DropRole { .. }
            | A::GrantRole { .. }
            | A::RevokeRole { .. }
            | A::GrantPrivilege { .. }
            | A::RevokePrivilege { .. }
            | A::ShowRoles
            | A::ShowGrants { .. }
            | A::ShowRules
            | A::CreateRule { .. }
            | A::DropRule { .. }
            | A::EvaluateRules { .. } => None,
        }
    }

    /// Returns true if this query only reads data and has no write side effects.
    /// Used to determine lock type: read lock for read-only, write lock for mutations.
    pub fn is_read_only(&self) -> bool {
        match self {
            // Pure reads
            QueryAst::Select { .. } => true,
            QueryAst::Match { .. } => true,
            QueryAst::VectorSearch { .. } => true,
            QueryAst::Explain { .. } => true,
            QueryAst::ExplainReasoning { .. } => true,
            QueryAst::Infer { .. } => true,

            // Writes
            QueryAst::Insert { .. } => false,
            QueryAst::BatchInsert { .. } => false,
            QueryAst::BatchUpsert { .. } => false,
            QueryAst::InsertSelect { .. } => false,
            QueryAst::Upsert { .. } => false,
            QueryAst::Update { .. } => false,
            QueryAst::Delete { .. } => false,
            QueryAst::TruncateTable { .. } => false,
            QueryAst::Import { .. } => false,
            QueryAst::Copy { .. } => false,

            // DDL
            QueryAst::CreateOntology { .. } => false,
            QueryAst::CreateIndex { .. } => false,
            QueryAst::CreateNgramIndex { .. } => false,
            QueryAst::CreateCompositeIndex { .. } => false,
            QueryAst::DropIndex { .. } => false,
            QueryAst::CreateVectorIndex { .. } => false,
            QueryAst::DropVectorIndex { .. } => false,
            QueryAst::CompactVectorIndex { .. } => false,
            QueryAst::CreateMaterializedView { .. } => false,
            QueryAst::DropMaterializedView { .. } => false,
            QueryAst::RefreshMaterializedView { .. } => false,
            QueryAst::VacuumTable { .. } => false,
            QueryAst::ShowTableStats { .. } => false,
            QueryAst::ShowClasses => true,
            QueryAst::ShowSchemas => true,
            QueryAst::Describe { .. } => true,
            QueryAst::CreateOntologyProperty { .. } => false,
            QueryAst::AlterOntologyProperty { .. } => false,
            QueryAst::AlterOntologyAddClass { .. } => false,
            QueryAst::AlterOntologyAddProperty { .. } => false,
            QueryAst::AlterClassExtends { .. } => false,
            QueryAst::AlterClassDisjoint { .. } => false,
            QueryAst::AlterClassUnique { .. } => false,
            QueryAst::AlterClassRestriction { .. } => false,

            // RBAC administration (M1): SHOW reads, mutations write the policy state
            QueryAst::ShowRoles => true,
            QueryAst::ShowGrants { .. } => true,
            QueryAst::CreateUser { .. } => false,
            QueryAst::DropUser { .. } => false,
            QueryAst::AlterUserPassword { .. } => false,
            QueryAst::RotateToken { .. } => false,
            QueryAst::CreateRole { .. } => false,
            QueryAst::DropRole { .. } => false,
            QueryAst::GrantRole { .. } => false,
            QueryAst::RevokeRole { .. } => false,
            QueryAst::GrantPrivilege { .. } => false,
            QueryAst::RevokePrivilege { .. } => false,

            // Transaction control
            QueryAst::Begin => false,
            QueryAst::Commit => false,
            QueryAst::Rollback => false,

            // ANALYZE writes statistics
            QueryAst::Analyze { .. } => false,

            // UNION and WITH are conservatively treated as writes
            // because they can contain INSERT...SELECT or write CTEs
            QueryAst::Union { .. } => false,
            QueryAst::With { .. } => false,

            // Graph queries
            QueryAst::CreateVertexTable { .. } => false,
            QueryAst::CreateEdgeTable { .. } => false,
            QueryAst::InsertVertex { .. } => false,
            QueryAst::InsertEdge { .. } => false,
            QueryAst::GraphTraverse { .. } => true,
            QueryAst::GraphMatch { .. } => true,
            QueryAst::GraphShortestPath { .. } => true,
            QueryAst::GraphAnalyze { .. } => true,

            // Backup/Restore/Flush/Activate
            QueryAst::SystemActivate { .. } => false,
            QueryAst::Backup { .. } => false,
            QueryAst::Restore { .. } => false,
            QueryAst::Flush => false,

            // Namespace operations
            QueryAst::CreateNamespace { .. } => false,
            QueryAst::DropNamespace { .. } => false,
            QueryAst::UseNamespace { .. } => false,

            // Ontology operations
            QueryAst::DropOntology { .. } => false,
            QueryAst::DropOntologyProperty { .. } => false,

            // STTRL rule management
            QueryAst::ShowRules => true,
            QueryAst::EvaluateRules { .. } => true,
            QueryAst::CreateRule { .. } => false,
            QueryAst::DropRule { .. } => false,
        }
    }

    /// Substitutes positional parameters ($1, $2, etc.) with actual values.
    /// Returns a new AST with all parameters replaced.
    pub fn substitute_params(&self, params: &[LiteralValue]) -> Result<QueryAst> {
        let mut substitutor = ParamSubstitutor { params };
        substitutor.substitute_ast(self)
    }

    /// Returns true if this AST contains any parameter placeholders.
    pub fn has_params(&self) -> bool {
        let checker = ParamChecker { found: false };
        checker.check_ast(self)
    }
}

/// Helper to check if an AST contains parameters.
struct ParamChecker {
    found: bool,
}

impl ParamChecker {
    fn check_ast(mut self, ast: &QueryAst) -> bool {
        self.visit_ast(ast);
        self.found
    }

    fn visit_ast(&mut self, ast: &QueryAst) {
        if self.found {
            return;
        }
        match ast {
            QueryAst::Select { filter, .. } => {
                if let Some(f) = filter {
                    self.visit_filter(f);
                }
            }
            QueryAst::Insert { values, .. } => {
                for v in values {
                    self.visit_value(v);
                }
            }
            QueryAst::Update {
                assignments,
                filter,
                ..
            } => {
                for (_, v) in assignments {
                    self.visit_value(v);
                }
                if let Some(f) = filter {
                    self.visit_filter(f);
                }
            }
            QueryAst::Delete { filter, .. } => {
                if let Some(f) = filter {
                    self.visit_filter(f);
                }
            }
            _ => {}
        }
    }

    fn visit_filter(&mut self, filter: &FilterExpr) {
        if self.found {
            return;
        }
        match filter {
            FilterExpr::Eq(_, v)
            | FilterExpr::Ne(_, v)
            | FilterExpr::Gt(_, v)
            | FilterExpr::Lt(_, v)
            | FilterExpr::Gte(_, v)
            | FilterExpr::Lte(_, v) => self.visit_value(v),
            FilterExpr::Between(_, lo, hi) => {
                self.visit_value(lo);
                self.visit_value(hi);
            }
            FilterExpr::In(_, vals) => {
                for v in vals {
                    self.visit_value(v);
                }
            }
            FilterExpr::Not(f) => self.visit_filter(f),
            FilterExpr::And(l, r) | FilterExpr::Or(l, r) => {
                self.visit_filter(l);
                self.visit_filter(r);
            }
            _ => {}
        }
    }

    fn visit_value(&mut self, value: &LiteralValue) {
        match value {
            LiteralValue::ParamIndex(_) | LiteralValue::ParamName(_) => {
                self.found = true;
            }
            _ => {}
        }
    }
}

/// Helper to substitute parameters in an AST.
struct ParamSubstitutor<'a> {
    params: &'a [LiteralValue],
}

impl<'a> ParamSubstitutor<'a> {
    fn substitute_ast(&mut self, ast: &QueryAst) -> Result<QueryAst> {
        match ast {
            QueryAst::Select {
                distinct,
                columns,
                from,
                from_alias,
                joins,
                filter,
                group_by,
                having,
                order_by,
                limit,
                offset,
            } => Ok(QueryAst::Select {
                distinct: *distinct,
                columns: columns.clone(),
                from: from.clone(),
                from_alias: from_alias.clone(),
                joins: joins.clone(),
                filter: filter
                    .as_ref()
                    .map(|f| self.substitute_filter(f))
                    .transpose()?,
                group_by: group_by.clone(),
                having: having
                    .as_ref()
                    .map(|f| self.substitute_filter(f))
                    .transpose()?,
                order_by: order_by.clone(),
                limit: *limit,
                offset: *offset,
            }),
            QueryAst::Insert {
                class,
                columns,
                values,
            } => Ok(QueryAst::Insert {
                class: class.clone(),
                columns: columns.clone(),
                values: values
                    .iter()
                    .map(|v| self.substitute_value(v))
                    .collect::<Result<Vec<_>>>()?,
            }),
            QueryAst::Update {
                class,
                assignments,
                filter,
                limit,
            } => Ok(QueryAst::Update {
                class: class.clone(),
                assignments: assignments
                    .iter()
                    .map(|(k, v)| Ok((k.clone(), self.substitute_value(v)?)))
                    .collect::<Result<Vec<_>>>()?,
                filter: filter
                    .as_ref()
                    .map(|f| self.substitute_filter(f))
                    .transpose()?,
                limit: *limit,
            }),
            QueryAst::Delete { class, filter } => Ok(QueryAst::Delete {
                class: class.clone(),
                filter: filter
                    .as_ref()
                    .map(|f| self.substitute_filter(f))
                    .transpose()?,
            }),
            // For other AST types, return as-is (no parameter substitution)
            _ => Ok(ast.clone()),
        }
    }

    fn substitute_filter(&mut self, filter: &FilterExpr) -> Result<FilterExpr> {
        match filter {
            FilterExpr::Eq(col, v) => Ok(FilterExpr::Eq(col.clone(), self.substitute_value(v)?)),
            FilterExpr::Ne(col, v) => Ok(FilterExpr::Ne(col.clone(), self.substitute_value(v)?)),
            FilterExpr::Gt(col, v) => Ok(FilterExpr::Gt(col.clone(), self.substitute_value(v)?)),
            FilterExpr::Lt(col, v) => Ok(FilterExpr::Lt(col.clone(), self.substitute_value(v)?)),
            FilterExpr::Gte(col, v) => Ok(FilterExpr::Gte(col.clone(), self.substitute_value(v)?)),
            FilterExpr::Lte(col, v) => Ok(FilterExpr::Lte(col.clone(), self.substitute_value(v)?)),
            FilterExpr::Between(col, lo, hi) => Ok(FilterExpr::Between(
                col.clone(),
                self.substitute_value(lo)?,
                self.substitute_value(hi)?,
            )),
            FilterExpr::In(col, vals) => Ok(FilterExpr::In(
                col.clone(),
                vals.iter()
                    .map(|v| self.substitute_value(v))
                    .collect::<Result<Vec<_>>>()?,
            )),
            FilterExpr::Not(f) => Ok(FilterExpr::Not(Box::new(self.substitute_filter(f)?))),
            FilterExpr::And(l, r) => Ok(FilterExpr::And(
                Box::new(self.substitute_filter(l)?),
                Box::new(self.substitute_filter(r)?),
            )),
            FilterExpr::Or(l, r) => Ok(FilterExpr::Or(
                Box::new(self.substitute_filter(l)?),
                Box::new(self.substitute_filter(r)?),
            )),
            // For other filter types, return as-is
            _ => Ok(filter.clone()),
        }
    }

    fn substitute_value(&mut self, value: &LiteralValue) -> Result<LiteralValue> {
        match value {
            LiteralValue::ParamIndex(idx) => {
                if *idx == 0 || *idx > self.params.len() {
                    return Err(CoreError::InvalidArgument(format!(
                        "parameter index ${} out of range (1-{})",
                        idx,
                        self.params.len()
                    )));
                }
                Ok(self.params[idx - 1].clone())
            }
            LiteralValue::ParamName(name) => {
                // Named parameters not yet supported in this simple implementation
                Err(CoreError::InvalidArgument(format!(
                    "named parameter :{} not yet supported, use positional $1, $2, etc.",
                    name
                )))
            }
            _ => Ok(value.clone()),
        }
    }
}

/// A CTE (Common Table Expression) definition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CteDefinition {
    /// Name of the CTE.
    pub name: String,
    /// Column aliases (optional).
    pub columns: Vec<String>,
    /// The CTE query.
    pub query: Box<QueryAst>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SelectColumns {
    All,
    Columns(Vec<SelectItem>),
}

/// A single item in SELECT: either a column reference, aggregate, or window function.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SelectItem {
    /// A regular column: `name` or `p.name`
    Column(String),
    /// An aggregate: `COUNT(*)`, `SUM(price) as total`
    Aggregate(AggregateExpr),
    /// A window function: `ROW_NUMBER() OVER (...)`
    WindowFunction(WindowExpr),
    /// A general expression: CASE WHEN, scalar subquery, arithmetic,
    /// or a built-in function call, with an optional output alias.
    Expression {
        expr: ValueExpr,
        alias: Option<String>,
    },
}

/// An aggregate function in SELECT: COUNT(*), COUNT(DISTINCT col), SUM(col), AVG(col), MIN(col), MAX(col)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AggregateExpr {
    pub func: AggregateFunc,
    pub arg: String, // column name or "*" for COUNT(*)
    pub alias: Option<String>,
    pub distinct: bool, // true for COUNT(DISTINCT col)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AggregateFunc {
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

/// A value expression that can appear in SELECT, HAVING, etc.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ValueExpr {
    /// Column reference: `name` or `p.name`
    Column(String),
    /// Literal value: 42, 'hello', NULL
    Literal(LiteralValue),
    /// CASE WHEN condition THEN result ... [ELSE default] END
    CaseWhen {
        when_branches: Vec<(FilterExpr, ValueExpr)>,
        else_expr: Option<Box<ValueExpr>>,
    },
    /// Scalar subquery: (SELECT col FROM table WHERE ...)
    ScalarSubquery(Box<QueryAst>),
    /// Arithmetic: left + right
    Arithmetic {
        op: ArithmeticOp,
        left: Box<ValueExpr>,
        right: Box<ValueExpr>,
    },
    /// Built-in function call: COALESCE(a, b, ...), CONCAT(a, b), etc.
    Function { name: String, args: Vec<ValueExpr> },
}

/// Arithmetic operators.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ArithmeticOp {
    Add,
    Sub,
    Mul,
    Div,
}

/// Window function expression.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowExpr {
    /// The window function type.
    pub func: WindowFunc,
    /// Function argument (column name or "*").
    pub arg: Option<String>,
    /// OVER clause specification.
    pub over: WindowSpec,
    /// Output column alias.
    pub alias: Option<String>,
}

/// Window function types.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WindowFunc {
    /// ROW_NUMBER() - sequential row number
    RowNumber,
    /// RANK() - rank with gaps for ties
    Rank,
    /// DENSE_RANK() - rank without gaps
    DenseRank,
    /// LAG(col, offset, default) - value from previous row
    Lag,
    /// LEAD(col, offset, default) - value from next row
    Lead,
    /// FIRST_VALUE(col) - first value in window
    FirstValue,
    /// LAST_VALUE(col) - last value in window
    LastValue,
    /// NTH_VALUE(col, n) - nth value in window
    NthValue,
    /// SUM(col) OVER (...) - cumulative sum
    Sum,
    /// AVG(col) OVER (...) - moving average
    Avg,
    /// MIN(col) OVER (...) - running minimum
    Min,
    /// MAX(col) OVER (...) - running maximum
    Max,
    /// COUNT(*) OVER (...) - running count
    Count,
}

/// Window specification (OVER clause).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowSpec {
    /// PARTITION BY columns.
    pub partition_by: Vec<String>,
    /// ORDER BY columns with direction.
    pub order_by: Vec<WindowOrderBy>,
    /// Frame specification (ROWS/RANGE).
    pub frame: Option<WindowFrame>,
}

/// ORDER BY column in window specification.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowOrderBy {
    pub column: String,
    pub ascending: bool,
}

/// Window frame specification.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowFrame {
    /// Frame type: ROWS or RANGE
    pub frame_type: WindowFrameType,
    /// Frame start boundary.
    pub start: WindowFrameBound,
    /// Frame end boundary (None = CURRENT ROW).
    pub end: Option<WindowFrameBound>,
}

/// Window frame type.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WindowFrameType {
    Rows,
    Range,
}

/// Window frame boundary.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WindowFrameBound {
    /// UNBOUNDED PRECEDING
    UnboundedPreceding,
    /// N PRECEDING (row count)
    Preceding(u64),
    /// INTERVAL '...' PRECEDING (time offset in nanoseconds)
    PrecedingInterval(i64),
    /// CURRENT ROW
    CurrentRow,
    /// N FOLLOWING (row count)
    Following(u64),
    /// INTERVAL '...' FOLLOWING (time offset in nanoseconds)
    FollowingInterval(i64),
    /// UNBOUNDED FOLLOWING
    UnboundedFollowing,
}

/// GROUP BY clause
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupByClause {
    pub columns: Vec<String>,
    /// Optional FILL(...) / INTERPOLATE strategy for empty groups (Phase 3).
    pub fill: Option<FillStrategy>,
}

/// Gap-fill strategy for missing GROUP BY buckets (SQL `FILL(...)` clause).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum FillStrategy {
    /// FILL(NULL) — leave missing buckets as NULL.
    Null,
    /// FILL(PREVIOUS) — carry the previous bucket's value forward.
    Previous,
    /// FILL(LINEAR) / INTERPOLATE — linear interpolation between neighbours.
    Linear,
    /// FILL(<number>) — constant fill value.
    Constant(f64),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum LiteralValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    /// Positional parameter placeholder ($1, $2, etc.)
    /// The value is the 1-based parameter index.
    ParamIndex(usize),
    /// Named parameter placeholder (:param_name)
    ParamName(String),
    /// Array literal ([1.0, 2.0, 3.0])
    Array(Vec<LiteralValue>),
    /// Column reference on the RHS of SET (e.g. `SET synonym = synonyms`).
    /// At execution time this copies the source column's value from the row.
    Column(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum FilterExpr {
    Eq(String, LiteralValue),
    Ne(String, LiteralValue),
    Gt(String, LiteralValue),
    Lt(String, LiteralValue),
    Gte(String, LiteralValue),
    Lte(String, LiteralValue),
    Like(String, String),                        // column LIKE 'pattern'
    Between(String, LiteralValue, LiteralValue), // column BETWEEN low AND high
    In(String, Vec<LiteralValue>),               // column IN (val1, val2, ...)
    InSubquery(String, Box<QueryAst>),           // column IN (SELECT ...)
    Exists(Box<QueryAst>),                       // EXISTS (SELECT ...)
    NotExists(Box<QueryAst>),                    // NOT EXISTS (SELECT ...)
    IsNull(String),                              // column IS NULL
    IsNotNull(String),                           // column IS NOT NULL
    Not(Box<FilterExpr>),                        // NOT (expr)
    And(Box<FilterExpr>, Box<FilterExpr>),
    Or(Box<FilterExpr>, Box<FilterExpr>),
    /// `ST_DISTANCE(col, ST_POINT(lon, lat)) < radius_m` (also `<=`, swapped args).
    /// Spatial-near predicate; the query planner may answer it via STIndex.
    SpatialNear {
        column: String,
        lon: f64,
        lat: f64,
        radius_m: f64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderBy {
    pub column: String,
    pub ascending: bool,
}

/// Join type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JoinType {
    Inner,
    Left,
    Right,
    Full,
    Cross,
}

/// A JOIN clause: JOIN <table> [AS <alias>] ON <left_col> = <right_col>
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinClause {
    pub table: String,
    pub alias: Option<String>,
    pub on: JoinOn,
    pub join_type: JoinType,
}

/// The ON condition of a JOIN: <left> = <right>
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinOn {
    pub left: String,
    pub right: String,
}

/// Parses SQL and OntoDB semantic queries into AST.
pub struct QueryParser;

impl QueryParser {
    pub fn parse(input: &str) -> Result<QueryAst> {
        let input = input.trim();
        if input.is_empty() {
            return Err(CoreError::InvalidArgument("empty query".to_string()));
        }

        // Use case-insensitive prefix matching without allocating a new string
        let starts_with = |kw: &str| find_ignore_ascii_case(input, kw) == Some(0);

        if starts_with("EXPLAIN") {
            Self::parse_explain(input)
        } else if starts_with("WITH") {
            Self::parse_with(input)
        } else if starts_with("CREATE DATATYPE PROPERTY")
            || starts_with("CREATE OBJECT PROPERTY")
            || starts_with("CREATE PROPERTY")
        {
            Self::parse_create_ontology_property(input)
        } else if starts_with("ALTER ONTOLOGY") {
            return Self::parse_alter_ontology(input);
        } else if starts_with("ALTER PROPERTY") {
            Self::parse_alter_ontology_property(input)
        } else if starts_with("ALTER CLASS") {
            Self::parse_alter_class(input)
        } else if starts_with("CREATE USER") || starts_with("CREATE SERVICE ACCOUNT") {
            Self::parse_create_user(input)
        } else if starts_with("DROP USER") {
            Self::parse_drop_user(input)
        } else if starts_with("ALTER USER") {
            Self::parse_alter_user_password(input)
        } else if starts_with("ROTATE TOKEN") {
            Self::parse_rotate_token(input)
        } else if starts_with("CREATE ROLE") {
            Self::parse_create_role(input)
        } else if starts_with("DROP ROLE") {
            Self::parse_drop_role(input)
        } else if starts_with("GRANT") {
            Self::parse_grant(input)
        } else if starts_with("REVOKE") {
            Self::parse_revoke(input)
        } else if starts_with("SHOW ROLES") {
            Ok(QueryAst::ShowRoles)
        } else if starts_with("SHOW GRANTS") {
            Self::parse_show_grants(input)
        } else if starts_with("CREATE ONTOLOGY") {
            Ok(QueryAst::CreateOntology {
                sql: input.to_string(),
            })
        } else if starts_with("DROP ONTOLOGY") {
            Self::parse_drop_ontology(input)
        } else if starts_with("CREATE VECTOR INDEX") {
            Self::parse_create_vector_index(input)
        } else if starts_with("DROP VECTOR INDEX") {
            Self::parse_drop_vector_index(input)
        } else if starts_with("COMPACT VECTOR INDEX") {
            Self::parse_compact_vector_index(input)
        } else if starts_with("VECTOR SEARCH") {
            Self::parse_vector_search(input)
        } else if starts_with("CREATE MATERIALIZED VIEW") {
            Self::parse_create_materialized_view(input)
        } else if starts_with("DROP MATERIALIZED VIEW") {
            Self::parse_drop_materialized_view(input)
        } else if starts_with("REFRESH MATERIALIZED VIEW") {
            Self::parse_refresh_materialized_view(input)
        } else if starts_with("CREATE NGRAM INDEX") {
            Self::parse_create_ngram_index(input)
        } else if starts_with("CREATE INDEX") {
            Self::parse_create_index(input)
        } else if starts_with("DROP INDEX") {
            Self::parse_drop_index(input)
        } else if starts_with("VACUUM TABLE") {
            let rest = input[12..].trim().to_string();
            Ok(QueryAst::VacuumTable { class: rest })
        } else if starts_with("TRUNCATE TABLE") {
            let rest = input[14..].trim().to_string();
            Ok(QueryAst::TruncateTable { class: rest })
        } else if starts_with("TRUNCATE") {
            let rest = input[8..].trim().to_string();
            Ok(QueryAst::TruncateTable { class: rest })
        } else if starts_with("SHOW TABLE STATS") {
            let rest = input[16..].trim().to_string();
            Ok(QueryAst::ShowTableStats { class: rest })
        } else if starts_with("SHOW CLASSES") || starts_with("SHOW TABLES") {
            Ok(QueryAst::ShowClasses)
        } else if starts_with("SHOW SCHEMAS") {
            Ok(QueryAst::ShowSchemas)
        } else if starts_with("SHOW RULES") {
            Ok(QueryAst::ShowRules)
        } else if starts_with("CREATE RULE") {
            Self::parse_create_rule(input)
        } else if starts_with("DROP RULE") {
            Self::parse_drop_rule(input)
        } else if starts_with("EVALUATE") {
            Self::parse_evaluate_rules(input)
        } else if starts_with("SHOW COLUMNS FROM") {
            let rest = input["SHOW COLUMNS FROM".len()..].trim().to_string();
            Ok(QueryAst::Describe { class: rest })
        } else if starts_with("DESCRIBE") || starts_with("DESC ") {
            let rest = if starts_with("DESCRIBE") {
                input["DESCRIBE".len()..].trim().to_string()
            } else {
                input["DESC".len()..].trim().to_string()
            };
            Ok(QueryAst::Describe { class: rest })
        } else if starts_with("ANALYZE") {
            Self::parse_analyze(input)
        } else if starts_with("BEGIN") {
            Ok(QueryAst::Begin)
        } else if starts_with("COMMIT") {
            Ok(QueryAst::Commit)
        } else if starts_with("ROLLBACK") {
            Ok(QueryAst::Rollback)
        } else if starts_with("IMPORT") {
            Self::parse_import(input)
        } else if starts_with("COPY") {
            Self::parse_copy(input)
        } else if starts_with("INSERT") {
            Self::parse_insert(input)
        } else if starts_with("SELECT") {
            let ast = Self::parse_select(input)?;
            Self::try_wrap_union(input, ast)
        } else if starts_with("UPDATE") {
            Self::parse_update(input)
        } else if starts_with("DELETE") {
            Self::parse_delete(input)
        } else if starts_with("MATCH") {
            Self::parse_match(input)
        } else if starts_with("CREATE VERTEX TABLE") {
            Self::parse_create_vertex_table(input)
        } else if starts_with("CREATE EDGE TABLE") {
            Self::parse_create_edge_table(input)
        } else if starts_with("INSERT VERTEX") {
            Self::parse_insert_vertex(input)
        } else if starts_with("INSERT EDGE") {
            Self::parse_insert_edge(input)
        } else if starts_with("GRAPH TRAVERSE") {
            Self::parse_graph_traverse(input)
        } else if starts_with("GRAPH ANALYZE") {
            Self::parse_graph_analyze(input)
        } else if starts_with("GRAPH MATCH") {
            Self::parse_graph_match(input)
        } else if starts_with("GRAPH SHORTEST PATH") {
            Self::parse_graph_shortest_path(input)
        } else if starts_with("SYSTEM ACTIVATE") {
            Self::parse_system_activate(input)
        } else if starts_with("BACKUP") {
            Self::parse_backup(input)
        } else if starts_with("RESTORE") {
            Self::parse_restore(input)
        } else if starts_with("FLUSH") {
            Ok(QueryAst::Flush)
        } else {
            Err(CoreError::InvalidArgument(format!(
                "unsupported query: {}",
                input
            )))
        }
    }

    // ─── RBAC administration parsing (M1) ──────────────────────────────────

    /// First whitespace-delimited word plus the trimmed remainder.
    fn split_word(s: &str) -> Option<(&str, &str)> {
        let s = s.trim_start();
        let i = s.find(char::is_whitespace).unwrap_or(s.len());
        let (w, r) = s.split_at(i);
        if w.is_empty() {
            None
        } else {
            Some((w, r.trim_start()))
        }
    }

    /// Extract a single-quoted string, returning it and the trimmed rest.
    fn take_quoted(s: &str) -> Option<(String, &str)> {
        let s = s.trim_start();
        let after = &s[s.find('\'')? + 1..];
        let end = after.find('\'')?;
        Some((after[..end].to_string(), after[end + 1..].trim_start()))
    }

    fn parse_action(word: &str) -> Result<onto_core::policy::Action> {
        use onto_core::policy::Action;
        match word.to_ascii_uppercase().as_str() {
            "READ" => Ok(Action::Read),
            "WRITE" => Ok(Action::Write),
            "DDL" => Ok(Action::Ddl),
            "INFER" => Ok(Action::Infer),
            _ => Err(CoreError::InvalidArgument(format!(
                "unknown action {word:?} (use READ|WRITE|DDL|INFER)"
            ))),
        }
    }

    /// `ns.cls` → Class{ns, class}; bare `cls` → Class{_default, class}.
    fn parse_class_ref(token: &str) -> Result<onto_core::policy::ObjectRef> {
        use onto_core::policy::ObjectRef;
        match token.split_once('.') {
            Some((ns, class)) if !ns.is_empty() && !class.is_empty() => Ok(ObjectRef::Class {
                ns: ns.to_string(),
                class: class.to_string(),
            }),
            None if !token.is_empty() => Ok(ObjectRef::Class {
                ns: "_default".to_string(),
                class: token.to_string(),
            }),
            _ => Err(CoreError::InvalidArgument(format!(
                "bad class reference {token:?} (use [ns.]class)"
            ))),
        }
    }

    fn parse_create_user(input: &str) -> Result<QueryAst> {
        let (service_account, rest) = if input.starts_with("CREATE SERVICE ACCOUNT") {
            (true, &input["CREATE SERVICE ACCOUNT".len()..])
        } else {
            (false, &input["CREATE USER".len()..])
        };
        let (id, rest) = Self::split_word(rest.trim()).ok_or_else(|| {
            CoreError::InvalidArgument(
                "usage: CREATE USER <id> [WITH PASSWORD '<pw>'] | CREATE SERVICE ACCOUNT <id>"
                    .to_string(),
            )
        })?;
        let password = if rest.is_empty() {
            None
        } else {
            let r = rest.strip_prefix("WITH").unwrap_or(rest).trim_start();
            let r = r.strip_prefix("PASSWORD").ok_or_else(|| {
                CoreError::InvalidArgument("usage: … WITH PASSWORD '<pw>'".to_string())
            })?;
            Some(
                Self::take_quoted(r)
                    .ok_or_else(|| {
                        CoreError::InvalidArgument("password must be single-quoted".to_string())
                    })?
                    .0,
            )
        };
        Ok(QueryAst::CreateUser {
            id: id.to_string(),
            service_account,
            password,
        })
    }

    fn parse_drop_user(input: &str) -> Result<QueryAst> {
        let (id, rest) = Self::split_word(input["DROP USER".len()..].trim())
            .ok_or_else(|| CoreError::InvalidArgument("usage: DROP USER <id>".to_string()))?;
        if !rest.is_empty() {
            return Err(CoreError::InvalidArgument(format!(
                "trailing input in DROP USER: {rest}"
            )));
        }
        Ok(QueryAst::DropUser { id: id.to_string() })
    }

    fn parse_alter_user_password(input: &str) -> Result<QueryAst> {
        let (id, rest) = Self::split_word(input["ALTER USER".len()..].trim()).ok_or_else(|| {
            CoreError::InvalidArgument("usage: ALTER USER <id> PASSWORD '<pw>'".to_string())
        })?;
        let r = rest.strip_prefix("PASSWORD").ok_or_else(|| {
            CoreError::InvalidArgument("usage: ALTER USER <id> PASSWORD '<pw>'".to_string())
        })?;
        let (pw, rest) = Self::take_quoted(r).ok_or_else(|| {
            CoreError::InvalidArgument("password must be single-quoted".to_string())
        })?;
        if !rest.is_empty() {
            return Err(CoreError::InvalidArgument(format!(
                "trailing input in ALTER USER: {rest}"
            )));
        }
        Ok(QueryAst::AlterUserPassword {
            id: id.to_string(),
            password: pw,
        })
    }

    /// Parses: ROTATE TOKEN <principal>
    fn parse_rotate_token(input: &str) -> Result<QueryAst> {
        let (id, rest) =
            Self::split_word(input["ROTATE TOKEN".len()..].trim()).ok_or_else(|| {
                CoreError::InvalidArgument("usage: ROTATE TOKEN <principal>".to_string())
            })?;
        if !rest.is_empty() {
            return Err(CoreError::InvalidArgument(format!(
                "trailing input in ROTATE TOKEN: {rest}"
            )));
        }
        Ok(QueryAst::RotateToken { id: id.to_string() })
    }

    fn parse_create_role(input: &str) -> Result<QueryAst> {
        let (name, rest) = Self::split_word(input["CREATE ROLE".len()..].trim())
            .ok_or_else(|| CoreError::InvalidArgument("usage: CREATE ROLE <name>".to_string()))?;
        if !rest.is_empty() {
            return Err(CoreError::InvalidArgument(format!(
                "trailing input in CREATE ROLE: {rest}"
            )));
        }
        Ok(QueryAst::CreateRole {
            name: name.to_string(),
        })
    }

    fn parse_drop_role(input: &str) -> Result<QueryAst> {
        let (name, rest) = Self::split_word(input["DROP ROLE".len()..].trim())
            .ok_or_else(|| CoreError::InvalidArgument("usage: DROP ROLE <name>".to_string()))?;
        if !rest.is_empty() {
            return Err(CoreError::InvalidArgument(format!(
                "trailing input in DROP ROLE: {rest}"
            )));
        }
        Ok(QueryAst::DropRole {
            name: name.to_string(),
        })
    }

    fn parse_grant(input: &str) -> Result<QueryAst> {
        let rest = input["GRANT".len()..].trim();
        if let Some(r) = rest.strip_prefix("ROLE") {
            // GRANT ROLE <role> TO <principal>
            let (role, r) = Self::split_word(r.trim()).ok_or_else(|| {
                CoreError::InvalidArgument("usage: GRANT ROLE <role> TO <principal>".to_string())
            })?;
            let (kw, principal) = Self::split_word(r).ok_or_else(|| {
                CoreError::InvalidArgument("usage: GRANT ROLE <role> TO <principal>".to_string())
            })?;
            if !kw.eq_ignore_ascii_case("TO") {
                return Err(CoreError::InvalidArgument(format!(
                    "expected TO, got {kw:?}"
                )));
            }
            return Ok(QueryAst::GrantRole {
                role: role.to_string(),
                principal: principal.to_string(),
            });
        }
        // GRANT <action> ON NAMESPACE <ns> TO <role>
        // GRANT <action> ON CLASS <ns.cls> TO <role>
        // GRANT INFER ON RULE <rule> TO <role>  (derived-read exemption, design §7.3 C)
        let (action, r) = Self::split_word(rest).ok_or_else(|| {
            CoreError::InvalidArgument(
                "usage: GRANT <READ|WRITE|DDL|INFER> ON NAMESPACE <ns> | ON CLASS <cls> | ON RULE <rule> TO <role>"
                    .to_string(),
            )
        })?;
        let action = Self::parse_action(action)?;
        let (on, r) = Self::split_word(r).ok_or_else(|| {
            CoreError::InvalidArgument("expected ON NAMESPACE|CLASS|RULE".to_string())
        })?;
        if !on.eq_ignore_ascii_case("ON") {
            return Err(CoreError::InvalidArgument(format!(
                "expected ON, got {on:?}"
            )));
        }
        let (kind, r) = Self::split_word(r).ok_or_else(|| {
            CoreError::InvalidArgument("expected NAMESPACE|CLASS|RULE".to_string())
        })?;
        let (target, props, r) = Self::parse_target_with_props(r)?;
        let object = match kind.to_ascii_uppercase().as_str() {
            "NAMESPACE" => {
                if !props.is_empty() {
                    return Err(CoreError::InvalidArgument(
                        "property lists are only valid on CLASS grants".to_string(),
                    ));
                }
                onto_core::policy::ObjectRef::Namespace(target)
            }
            "CLASS" => Self::parse_class_ref(&target)?,
            "RULE" => {
                if !props.is_empty() {
                    return Err(CoreError::InvalidArgument(
                        "property lists are only valid on CLASS grants".to_string(),
                    ));
                }
                onto_core::policy::ObjectRef::Rule(target)
            }
            _ => {
                return Err(CoreError::InvalidArgument(format!(
                    "expected NAMESPACE|CLASS|RULE, got {kind:?}"
                )))
            }
        };
        // Optional `ONLY` — stops `is_a` subclass expansion (design §7.1).
        // Only meaningful on CLASS grants.
        let (r, only) = Self::parse_only(r, &object)?;
        let (kw, r) = Self::split_word(r)
            .ok_or_else(|| CoreError::InvalidArgument("usage: … TO <role>".to_string()))?;
        if !kw.eq_ignore_ascii_case("TO") {
            return Err(CoreError::InvalidArgument(format!(
                "expected TO, got {kw:?}"
            )));
        }
        let (role, r) = Self::split_word(r)
            .ok_or_else(|| CoreError::InvalidArgument("usage: … TO <role>".to_string()))?;
        // Optional trailing `WITH GRANT OPTION` (design §5/§18.3, T4.5) —
        // the grantee may delegate this grant. Nothing else may follow.
        let with_grant_option = Self::parse_with_grant_option(r)?;
        Ok(QueryAst::GrantPrivilege {
            action,
            object,
            role: role.to_string(),
            only,
            props,
            with_grant_option,
        })
    }

    /// Parse an optional trailing `ONLY` keyword after a GRANT/REVOKE target.
    /// Returns the remaining input (unchanged when `ONLY` is absent) and the
    /// flag. `ONLY` is only valid on `CLASS` targets (it stops subclass
    /// expansion; namespace cascade is not `is_a` inheritance, design §6/§7.1).
    fn parse_only<'a>(
        r: &'a str,
        object: &onto_core::policy::ObjectRef,
    ) -> Result<(&'a str, bool)> {
        let Some((kw, rest)) = Self::split_word(r) else {
            return Ok((r, false));
        };
        if !kw.eq_ignore_ascii_case("ONLY") {
            return Ok((r, false));
        }
        if !matches!(object, onto_core::policy::ObjectRef::Class { .. }) {
            return Err(CoreError::InvalidArgument(
                "ONLY is only valid on CLASS grants".to_string(),
            ));
        }
        Ok((rest, true))
    }

    /// Parse the optional trailing `WITH GRANT OPTION` after a GRANT
    /// statement's role name (design §5/§18.3, T4.5). Any other trailing
    /// input is a hard error — the statement ends at the role name unless
    /// the delegation flag follows.
    fn parse_with_grant_option(r: &str) -> Result<bool> {
        let r = r.trim();
        if r.is_empty() {
            return Ok(false);
        }
        let (kw, rest) = Self::split_word(r)
            .ok_or_else(|| CoreError::InvalidArgument("expected WITH GRANT OPTION".to_string()))?;
        if !kw.eq_ignore_ascii_case("WITH") {
            return Err(CoreError::InvalidArgument(format!(
                "expected WITH GRANT OPTION, got {kw:?}"
            )));
        }
        let (kw, rest) = Self::split_word(rest)
            .ok_or_else(|| CoreError::InvalidArgument("expected WITH GRANT OPTION".to_string()))?;
        if !kw.eq_ignore_ascii_case("GRANT") {
            return Err(CoreError::InvalidArgument(format!(
                "expected WITH GRANT OPTION, got WITH {kw:?}"
            )));
        }
        let (kw, rest) = Self::split_word(rest)
            .ok_or_else(|| CoreError::InvalidArgument("expected WITH GRANT OPTION".to_string()))?;
        if !kw.eq_ignore_ascii_case("OPTION") {
            return Err(CoreError::InvalidArgument(format!(
                "expected WITH GRANT OPTION, got WITH GRANT {kw:?}"
            )));
        }
        if !rest.trim().is_empty() {
            return Err(CoreError::InvalidArgument(format!(
                "trailing input after WITH GRANT OPTION: {rest}"
            )));
        }
        Ok(true)
    }

    /// Parse `<name>` or `<name>(<prop>, <prop>, …)` after NAMESPACE|CLASS.
    /// Returns the bare target name, the optional property list (design §7.2)
    /// and the remaining input. The property list is rejected for NAMESPACE
    /// targets by the caller.
    fn parse_target_with_props<'a>(r: &'a str) -> Result<(String, Vec<String>, &'a str)> {
        let r = r.trim_start();
        let name_end = r
            .find(|c: char| c == '(' || c.is_whitespace())
            .unwrap_or(r.len());
        let (name, rest) = r.split_at(name_end);
        if name.is_empty() {
            return Err(CoreError::InvalidArgument(
                "expected namespace/class name".to_string(),
            ));
        }
        let rest = rest.trim_start();
        if !rest.starts_with('(') {
            return Ok((name.to_string(), Vec::new(), rest));
        }
        let close = rest
            .find(')')
            .ok_or_else(|| CoreError::InvalidArgument("unterminated property list".to_string()))?;
        let mut props = Vec::new();
        for p in rest[1..close].split(',') {
            let p = p.trim();
            if p.is_empty() {
                return Err(CoreError::InvalidArgument(
                    "empty property name in list".to_string(),
                ));
            }
            if !p.chars().all(|c| c.is_alphanumeric() || c == '_') {
                return Err(CoreError::InvalidArgument(format!(
                    "bad property name {p:?}"
                )));
            }
            props.push(p.to_string());
        }
        Ok((name.to_string(), props, rest[close + 1..].trim_start()))
    }

    fn parse_revoke(input: &str) -> Result<QueryAst> {
        let rest = input["REVOKE".len()..].trim();
        if let Some(r) = rest.strip_prefix("ROLE") {
            let (role, r) = Self::split_word(r.trim()).ok_or_else(|| {
                CoreError::InvalidArgument("usage: REVOKE ROLE <role> FROM <principal>".to_string())
            })?;
            let (kw, principal) = Self::split_word(r).ok_or_else(|| {
                CoreError::InvalidArgument("usage: REVOKE ROLE <role> FROM <principal>".to_string())
            })?;
            if !kw.eq_ignore_ascii_case("FROM") {
                return Err(CoreError::InvalidArgument(format!(
                    "expected FROM, got {kw:?}"
                )));
            }
            return Ok(QueryAst::RevokeRole {
                role: role.to_string(),
                principal: principal.to_string(),
            });
        }
        // REVOKE <action> ON NAMESPACE <ns> FROM <role> / … ON CLASS <cls> …
        // / REVOKE INFER ON RULE <rule> FROM <role>
        let (action, r) = Self::split_word(rest).ok_or_else(|| {
            CoreError::InvalidArgument(
                "usage: REVOKE <READ|WRITE|DDL|INFER> ON NAMESPACE <ns> | ON CLASS <cls> | ON RULE <rule> FROM <role>"
                    .to_string(),
            )
        })?;
        let action = Self::parse_action(action)?;
        let (on, r) = Self::split_word(r).ok_or_else(|| {
            CoreError::InvalidArgument("expected ON NAMESPACE|CLASS|RULE".to_string())
        })?;
        if !on.eq_ignore_ascii_case("ON") {
            return Err(CoreError::InvalidArgument(format!(
                "expected ON, got {on:?}"
            )));
        }
        let (kind, r) = Self::split_word(r).ok_or_else(|| {
            CoreError::InvalidArgument("expected NAMESPACE|CLASS|RULE".to_string())
        })?;
        let (target, props, r) = Self::parse_target_with_props(r)?;
        let object = match kind.to_ascii_uppercase().as_str() {
            "NAMESPACE" => {
                if !props.is_empty() {
                    return Err(CoreError::InvalidArgument(
                        "property lists are only valid on CLASS grants".to_string(),
                    ));
                }
                onto_core::policy::ObjectRef::Namespace(target)
            }
            "CLASS" => Self::parse_class_ref(&target)?,
            "RULE" => {
                if !props.is_empty() {
                    return Err(CoreError::InvalidArgument(
                        "property lists are only valid on CLASS grants".to_string(),
                    ));
                }
                onto_core::policy::ObjectRef::Rule(target)
            }
            _ => {
                return Err(CoreError::InvalidArgument(format!(
                    "expected NAMESPACE|CLASS|RULE, got {kind:?}"
                )))
            }
        };
        // Optional `ONLY` — limits the carve-out to the class itself.
        let (r, only) = Self::parse_only(r, &object)?;
        let (kw, r) = Self::split_word(r)
            .ok_or_else(|| CoreError::InvalidArgument("usage: … FROM <role>".to_string()))?;
        if !kw.eq_ignore_ascii_case("FROM") {
            return Err(CoreError::InvalidArgument(format!(
                "expected FROM, got {kw:?}"
            )));
        }
        let (role, r) = Self::split_word(r)
            .ok_or_else(|| CoreError::InvalidArgument("usage: … FROM <role>".to_string()))?;
        // No delegation flag on REVOKE — `WITH GRANT OPTION` is a GRANT
        // tail (design §5). Anything trailing the role is a hard error.
        if !r.trim().is_empty() {
            return Err(CoreError::InvalidArgument(format!(
                "trailing input in REVOKE: {r}"
            )));
        }
        Ok(QueryAst::RevokePrivilege {
            action,
            object,
            role: role.to_string(),
            only,
            props,
        })
    }

    fn parse_show_grants(input: &str) -> Result<QueryAst> {
        let rest = input["SHOW GRANTS".len()..].trim();
        if rest.is_empty() {
            return Ok(QueryAst::ShowGrants { role: None });
        }
        let (kw, role) = Self::split_word(rest).ok_or_else(|| {
            CoreError::InvalidArgument("usage: SHOW GRANTS [FOR <role>]".to_string())
        })?;
        if !kw.eq_ignore_ascii_case("FOR") || role.is_empty() {
            return Err(CoreError::InvalidArgument(
                "usage: SHOW GRANTS [FOR <role>]".to_string(),
            ));
        }
        Ok(QueryAst::ShowGrants {
            role: Some(role.to_string()),
        })
    }

    /// `CREATE RULE <name> AS '<rule_type_json>' [DESCRIPTION '<desc>'] [ENABLED|DISABLED]`
    /// The rule_type_json is serde_json of `onto_core::sttrl::RuleType`.
    fn parse_create_rule(input: &str) -> Result<QueryAst> {
        let rest = input["CREATE RULE".len()..].trim();
        let (name, after_name) = Self::extract_quoted_or_word(rest);
        if name.is_empty() {
            return Err(CoreError::InvalidArgument(
                "usage: CREATE RULE <name> AS '<rule_type_json>'".to_string(),
            ));
        }
        let after_name = after_name.trim();
        if find_ignore_ascii_case(after_name, "AS") != Some(0) {
            return Err(CoreError::InvalidArgument(
                "expected AS '<rule_type_json>' after rule name".to_string(),
            ));
        }
        let json_part = after_name[2..].trim();
        let (rule_json, remaining) = Self::extract_quoted_or_word(json_part);
        // Validate JSON parses as RuleType
        if serde_json::from_str::<onto_core::sttrl::RuleType>(&rule_json).is_err() {
            return Err(CoreError::InvalidArgument(format!(
                "invalid rule type JSON: {rule_json}"
            )));
        }
        let mut description = String::new();
        let mut enabled = true;
        let mut rem = remaining.trim().to_string();
        while !rem.is_empty() {
            if find_ignore_ascii_case(&rem, "DESCRIPTION") == Some(0) {
                let after = rem["DESCRIPTION".len()..].trim().to_string();
                let (desc, rest2) = Self::extract_quoted_or_word(&after);
                description = desc;
                rem = rest2;
            } else if find_ignore_ascii_case(&rem, "DISABLED") == Some(0) {
                enabled = false;
                rem = rem["DISABLED".len()..].trim().to_string();
            } else if find_ignore_ascii_case(&rem, "ENABLED") == Some(0) {
                enabled = true;
                rem = rem["ENABLED".len()..].trim().to_string();
            } else {
                return Err(CoreError::InvalidArgument(format!(
                    "unexpected token in CREATE RULE: {rem}"
                )));
            }
        }
        Ok(QueryAst::CreateRule {
            name,
            rule_json,
            description,
            enabled,
        })
    }

    /// `DROP RULE <name>`
    fn parse_drop_rule(input: &str) -> Result<QueryAst> {
        let rest = input["DROP RULE".len()..].trim();
        if rest.is_empty() {
            return Err(CoreError::InvalidArgument(
                "usage: DROP RULE <name>".to_string(),
            ));
        }
        Ok(QueryAst::DropRule {
            name: rest.to_string(),
        })
    }

    /// `EVALUATE ENTITY '<id>' AT <lon>, <lat>, <ts>`
    fn parse_evaluate_rules(input: &str) -> Result<QueryAst> {
        let rest = input["EVALUATE".len()..].trim();
        if find_ignore_ascii_case(rest, "ENTITY") != Some(0) {
            return Err(CoreError::InvalidArgument(
                "usage: EVALUATE ENTITY '<id>' AT <lon>, <lat>, <ts>".to_string(),
            ));
        }
        let after_entity = rest["ENTITY".len()..].trim();
        let (entity_id, after_id) = Self::extract_quoted_or_word(after_entity);
        if entity_id.is_empty() {
            return Err(CoreError::InvalidArgument("missing entity id".to_string()));
        }
        let after_id = after_id.trim();
        if find_ignore_ascii_case(after_id, "AT") != Some(0) {
            return Err(CoreError::InvalidArgument(
                "expected AT <lon>, <lat>, <ts>".to_string(),
            ));
        }
        let coords = after_id[2..].trim();
        let parts: Vec<&str> = coords.split(',').map(|s| s.trim()).collect();
        if parts.len() != 3 {
            return Err(CoreError::InvalidArgument(
                "expected 3 values: lon, lat, timestamp".to_string(),
            ));
        }
        let lon: f64 = parts[0].parse().map_err(|_| {
            CoreError::InvalidArgument(format!("invalid lon: {}", parts[0]))
        })?;
        let lat: f64 = parts[1].parse().map_err(|_| {
            CoreError::InvalidArgument(format!("invalid lat: {}", parts[1]))
        })?;
        let timestamp: i64 = parts[2].parse().map_err(|_| {
            CoreError::InvalidArgument(format!("invalid timestamp: {}", parts[2]))
        })?;
        Ok(QueryAst::EvaluateRules {
            entity_id,
            lon,
            lat,
            timestamp,
        })
    }

    /// Parses EXPLAIN [REASONING] <query>
    fn parse_explain(input: &str) -> Result<QueryAst> {
        let (query_start, explain_reasoning) =
            if find_ignore_ascii_case(input, "EXPLAIN REASONING") == Some(0) {
                (17, true)
            } else if find_ignore_ascii_case(input, "EXPLAIN ANALYZE") == Some(0) {
                (14, false)
            } else if find_ignore_ascii_case(input, "EXPLAIN") == Some(0) {
                (7, false)
            } else {
                return Err(CoreError::InvalidArgument("expected EXPLAIN".to_string()));
            };

        let inner_query = input[query_start..].trim();
        if inner_query.is_empty() {
            return Err(CoreError::InvalidArgument(
                "expected query after EXPLAIN".to_string(),
            ));
        }

        let inner_ast = Self::parse(inner_query)?;
        if explain_reasoning {
            Ok(QueryAst::ExplainReasoning {
                query: Box::new(inner_ast),
            })
        } else {
            Ok(QueryAst::Explain {
                query: Box::new(inner_ast),
            })
        }
    }

    /// Parses WITH [RECURSIVE] <cte_name> AS (<query>) <main_query>
    fn parse_with(input: &str) -> Result<QueryAst> {
        if find_ignore_ascii_case(input, "WITH") != Some(0) {
            return Err(CoreError::InvalidArgument("expected WITH".to_string()));
        }

        let mut remaining = input[4..].trim();
        let mut recursive = false;

        // Check for RECURSIVE keyword
        if remaining.len() >= 9 && safe_slice(remaining, 0, 9).eq_ignore_ascii_case("RECURSIVE") {
            recursive = true;
            remaining = remaining[9..].trim();
        }

        let mut ctes = Vec::new();

        loop {
            // Parse CTE name
            let as_pos = find_ignore_ascii_case(remaining, " AS ").ok_or_else(|| {
                CoreError::InvalidArgument("expected 'AS' after CTE name".to_string())
            })?;

            let name_part = safe_slice(remaining, 0, as_pos).trim();
            remaining = safe_slice_from(remaining, as_pos + 4).trim();

            // Parse optional column aliases: "cte_name(col1, col2)" or just "cte_name"
            let (name, columns) = if let Some(paren_start) = name_part.find('(') {
                let close = name_part.rfind(')').ok_or_else(|| {
                    CoreError::InvalidArgument("expected ')' in CTE column list".to_string())
                })?;
                if paren_start + 1 >= close {
                    return Err(CoreError::InvalidArgument(
                        "empty or malformed CTE column list".to_string(),
                    ));
                }
                let cte_name = safe_slice(name_part, 0, paren_start).trim().to_string();
                let cols_str = safe_slice(name_part, paren_start + 1, close);
                let cols: Vec<String> = cols_str
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                (cte_name, cols)
            } else {
                (name_part.to_string(), Vec::new())
            };

            // Parse CTE query (parenthesized)
            if !remaining.starts_with('(') {
                return Err(CoreError::InvalidArgument(
                    "expected '(' for CTE query".to_string(),
                ));
            }

            // Find matching closing parenthesis
            let mut depth = 0;
            let mut in_quote: Option<char> = None;
            let mut close_pos = None;
            for (i, c) in remaining.char_indices() {
                if let Some(q) = in_quote {
                    if c == q {
                        in_quote = None;
                    }
                } else if c == '\'' || c == '"' {
                    in_quote = Some(c);
                } else if c == '(' {
                    depth += 1;
                } else if c == ')' {
                    depth -= 1;
                    if depth == 0 {
                        close_pos = Some(i);
                        break;
                    }
                }
            }

            let close = close_pos
                .ok_or_else(|| CoreError::InvalidArgument("unmatched '(' in CTE".to_string()))?;
            let cte_query_str = &remaining[1..close].trim();
            let cte_query = Self::parse(cte_query_str)?;

            ctes.push(CteDefinition {
                name,
                columns,
                query: Box::new(cte_query),
            });

            remaining = safe_slice_from(remaining, close + 1).trim();

            // Check for more CTEs (comma-separated)
            if remaining.starts_with(',') {
                remaining = remaining[1..].trim();
                continue;
            }

            break;
        }

        // Parse the main query
        let main_query = Self::parse(remaining)?;

        Ok(QueryAst::With {
            ctes,
            query: Box::new(main_query),
            recursive,
        })
    }

    /// Checks for UNION [ALL] in the input and wraps the first SELECT in a Union node.
    /// Returns the original AST if no UNION is found.
    fn try_wrap_union(input: &str, left: QueryAst) -> Result<QueryAst> {
        // Find UNION that's not inside parentheses
        let mut depth = 0i32;
        let mut in_quote: Option<char> = None;
        let bytes = input.as_bytes();
        let mut i = 0;

        while i + 5 <= bytes.len() {
            let b = bytes[i];
            // Skip non-ASCII bytes (multi-byte UTF-8 chars like Chinese)
            if b >= 0x80 {
                i += 1;
                // Skip continuation bytes (10xxxxxx)
                while i < bytes.len() && (bytes[i] & 0xC0) == 0x80 {
                    i += 1;
                }
                continue;
            }
            let c = b as char;
            if let Some(q) = in_quote {
                if c == q {
                    in_quote = None;
                }
            } else if c == '\'' || c == '"' {
                in_quote = Some(c);
            } else if c == '(' {
                depth += 1;
            } else if c == ')' {
                depth -= 1;
            } else if depth == 0 && find_ignore_ascii_case(&input[i..], "UNION") == Some(0) {
                let after = &safe_slice_from(input, i + 5).trim_start();
                let (all, rest) = if find_ignore_ascii_case(after, "ALL") == Some(0) {
                    (true, after[3..].trim())
                } else {
                    (false, after.trim())
                };
                let right = Self::parse(rest)?;
                return Ok(QueryAst::Union {
                    left: Box::new(left),
                    right: Box::new(right),
                    all,
                });
            }
            i += 1;
        }
        Ok(left)
    }

    /// Parses a subquery from parenthesized input: (SELECT ...)
    pub fn parse_subquery(input: &str) -> Result<QueryAst> {
        let input = input.trim();
        if !input.starts_with('(') {
            return Err(CoreError::InvalidArgument(
                "expected '(' for subquery".to_string(),
            ));
        }
        // Find matching closing paren
        let mut depth = 0;
        let mut in_quote: Option<char> = None;
        for (i, c) in input.char_indices() {
            if let Some(q) = in_quote {
                if c == q {
                    in_quote = None;
                }
            } else if c == '\'' || c == '"' {
                in_quote = Some(c);
            } else if c == '(' {
                depth += 1;
            } else if c == ')' {
                depth -= 1;
                if depth == 0 {
                    let inner = &input[1..i].trim();
                    return Self::parse(inner);
                }
            }
        }
        Err(CoreError::InvalidArgument(
            "unmatched '(' in subquery".to_string(),
        ))
    }

    /// Parses IMPORT INTO <class> FROM CSV/JSON '<file_path>'
    fn parse_import(input: &str) -> Result<QueryAst> {
        // IMPORT INTO <class> FROM <format> '<path>'
        let into_pos = find_ignore_ascii_case(input, "INTO").ok_or_else(|| {
            CoreError::InvalidArgument("expected 'INTO' after IMPORT".to_string())
        })?;

        let from_pos = find_ignore_ascii_case(input, " FROM ")
            .ok_or_else(|| CoreError::InvalidArgument("expected 'FROM' in IMPORT".to_string()))?;

        if into_pos + 4 >= from_pos {
            return Err(CoreError::InvalidArgument(
                "missing class name in IMPORT".to_string(),
            ));
        }
        let class = safe_slice(input, into_pos + 4, from_pos).trim().to_string();
        if class.is_empty() {
            return Err(CoreError::InvalidArgument(
                "missing class name in IMPORT".to_string(),
            ));
        }

        let after_from = safe_slice_from(input, from_pos + 6).trim();
        let starts_with = |kw: &str| find_ignore_ascii_case(after_from, kw) == Some(0);

        let format = if starts_with("CSV") {
            ImportFormat::Csv
        } else if starts_with("JSON") {
            ImportFormat::Json
        } else {
            return Err(CoreError::InvalidArgument(
                "expected CSV or JSON after FROM".to_string(),
            ));
        };

        // Extract file path (between quotes)
        let path_start = after_from
            .find('\'')
            .or_else(|| after_from.find('"'))
            .ok_or_else(|| {
                CoreError::InvalidArgument("expected quoted file path in IMPORT".to_string())
            })?;
        let quote_char = after_from.as_bytes()[path_start] as char;
        let path_end = safe_slice_from(after_from, path_start + 1)
            .find(quote_char)
            .ok_or_else(|| {
                CoreError::InvalidArgument("unterminated file path in IMPORT".to_string())
            })?;
        let file_path =
            safe_slice(after_from, path_start + 1, path_start + 1 + path_end).to_string();

        Ok(QueryAst::Import {
            class,
            file_path,
            format,
        })
    }

    /// Parses COPY <class> FROM '<file_path>' (FORMAT CSV|JSON)
    /// PostgreSQL-compatible bulk load syntax.
    fn parse_copy(input: &str) -> Result<QueryAst> {
        // COPY <class> FROM '<path>' (FORMAT CSV|JSON)
        let after_copy = input[4..].trim();

        let from_pos = find_ignore_ascii_case(after_copy, " FROM ")
            .ok_or_else(|| CoreError::InvalidArgument("expected 'FROM' in COPY".to_string()))?;

        let class = safe_slice(after_copy, 0, from_pos).trim().to_string();
        if class.is_empty() {
            return Err(CoreError::InvalidArgument(
                "missing class name in COPY".to_string(),
            ));
        }

        let after_from = safe_slice_from(after_copy, from_pos + 6).trim();

        // Extract file path (between quotes)
        let path_start = after_from
            .find('\'')
            .or_else(|| after_from.find('"'))
            .ok_or_else(|| {
                CoreError::InvalidArgument("expected quoted file path in COPY".to_string())
            })?;
        let quote_char = after_from.as_bytes()[path_start] as char;
        let path_end = safe_slice_from(after_from, path_start + 1)
            .find(quote_char)
            .ok_or_else(|| {
                CoreError::InvalidArgument("unterminated file path in COPY".to_string())
            })?;
        let file_path =
            safe_slice(after_from, path_start + 1, path_start + 1 + path_end).to_string();

        // Optional FORMAT clause
        let after_path = safe_slice_from(after_from, path_start + 1 + path_end + 1).trim();
        let format = if after_path.to_uppercase().starts_with("FORMAT CSV") {
            ImportFormat::Csv
        } else if after_path.to_uppercase().starts_with("FORMAT JSON") {
            ImportFormat::Json
        } else {
            // Default: detect by file extension
            if file_path.ends_with(".csv") {
                ImportFormat::Csv
            } else {
                ImportFormat::Json
            }
        };

        Ok(QueryAst::Copy {
            class,
            file_path,
            format,
        })
    }

    fn parse_insert(input: &str) -> Result<QueryAst> {
        let into_pos = find_ignore_ascii_case(input, "INTO")
            .ok_or_else(|| CoreError::InvalidArgument("expected 'INTO'".to_string()))?;

        // Check if this is INSERT INTO ... SELECT
        let select_pos = Self::find_unquoted(input, " SELECT ");
        if let Some(sp) = select_pos {
            let header = safe_slice(input, into_pos + 4, sp).trim();
            let (class, columns) = Self::parse_insert_header(header)?;
            let query_str = safe_slice_from(input, sp + 1).trim();
            let query = Self::parse(query_str)?;
            return Ok(QueryAst::InsertSelect {
                class,
                columns,
                query: Box::new(query),
            });
        }

        let values_pos = find_ignore_ascii_case(input, "VALUES")
            .ok_or_else(|| CoreError::InvalidArgument("expected 'VALUES'".to_string()))?;

        if values_pos < into_pos + 4 {
            return Err(CoreError::InvalidArgument(
                "malformed INSERT: 'VALUES' appears before 'INTO'".to_string(),
            ));
        }

        let header = safe_slice(input, into_pos + 4, values_pos).trim();
        let values_str = safe_slice_from(input, values_pos + 6).trim();

        let (class, columns) = Self::parse_insert_header(header)?;

        // Check for ON CONFLICT (UPSERT)
        let (values_str, upsert_info) =
            if let Some(oc_pos) = find_unquoted_ignore_ascii_case(values_str, " ON CONFLICT ") {
                let vals_part = safe_slice(values_str, 0, oc_pos);
                let conflict_part = &safe_slice_from(values_str, oc_pos + 13).trim();
                // Parse: (col) DO UPDATE SET col1 = val1, col2 = val2
                let do_update_pos = find_ignore_ascii_case(conflict_part, " DO UPDATE SET ")
                    .ok_or_else(|| {
                        CoreError::InvalidArgument(
                            "expected 'DO UPDATE SET' after ON CONFLICT".to_string(),
                        )
                    })?;
                let conflict_col = safe_slice(conflict_part, 0, do_update_pos).trim();
                let conflict_col = conflict_col
                    .trim_start_matches('(')
                    .trim_end_matches(')')
                    .trim()
                    .to_string();
                let set_part = safe_slice_from(conflict_part, do_update_pos + 15).trim();
                let assignments = Self::parse_set_assignments(set_part)?;
                (vals_part, Some((conflict_col, assignments)))
            } else {
                (values_str, None)
            };

        // Parse values: (val1, val2, ...) or (v1, v2), (v3, v4), ...
        let values_str = values_str.trim();

        // Detect batch insert: look for "), " pattern that's not inside nested parens
        // This is more robust than counting all opening parens
        let is_batch = {
            let mut depth = 0i32;
            let mut found_batch = false;
            let bytes = values_str.as_bytes();
            for i in 0..bytes.len() {
                match bytes[i] {
                    b'(' => depth += 1,
                    b')' => {
                        depth -= 1;
                        if depth == 0 && i + 1 < bytes.len() && bytes[i + 1] == b',' {
                            found_batch = true;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            found_batch
        };
        if is_batch {
            // Batch insert: (vals1), (vals2), ...
            let mut rows = Vec::new();
            let mut remaining = values_str;
            while remaining.starts_with('(') {
                let close = Self::find_matching_paren_simple(remaining)?;
                let vals_inner = &remaining[1..close];
                let values: Vec<LiteralValue> = Self::split_quoted(vals_inner, ',')
                    .iter()
                    .map(|s| Self::parse_literal(s.trim()))
                    .collect::<Result<Vec<_>>>()?;
                rows.push(values);
                remaining = safe_slice_from(remaining, close + 1).trim();
                if remaining.starts_with(',') {
                    remaining = remaining[1..].trim();
                }
            }
            if let Some((conflict_col, assignments)) = upsert_info {
                // Upsert with batch — return BatchUpsert for multiple rows
                if rows.len() == 1 {
                    Ok(QueryAst::Upsert {
                        class,
                        columns,
                        values: rows.into_iter().next().unwrap_or_default(),
                        conflict_column: conflict_col,
                        assignments,
                    })
                } else {
                    Ok(QueryAst::BatchUpsert {
                        class,
                        columns,
                        rows,
                        conflict_column: conflict_col,
                        assignments,
                    })
                }
            } else {
                Ok(QueryAst::BatchInsert {
                    class,
                    columns,
                    rows,
                })
            }
        } else {
            // Single insert
            if !values_str.starts_with('(') || !values_str.ends_with(')') {
                return Err(CoreError::InvalidArgument(
                    "expected '(values)'".to_string(),
                ));
            }
            let vals_inner = &values_str[1..values_str.len() - 1];
            let values: Vec<LiteralValue> = Self::split_quoted(vals_inner, ',')
                .iter()
                .map(|s| Self::parse_literal(s.trim()))
                .collect::<Result<Vec<_>>>()?;

            if let Some((conflict_col, assignments)) = upsert_info {
                Ok(QueryAst::Upsert {
                    class,
                    columns,
                    values,
                    conflict_column: conflict_col,
                    assignments,
                })
            } else {
                Ok(QueryAst::Insert {
                    class,
                    columns,
                    values,
                })
            }
        }
    }

    /// Parses INSERT header: class (col1, col2, ...)
    fn parse_insert_header(header: &str) -> Result<(String, Vec<String>)> {
        let paren_start = header
            .find('(')
            .ok_or_else(|| CoreError::InvalidArgument("expected '(' in INSERT".to_string()))?;
        let class = safe_slice(header, 0, paren_start).trim().to_string();
        let cols_str = safe_slice(header, paren_start + 1, header.len() - 1);
        let columns: Vec<String> = cols_str
            .split(',')
            .map(|s| Self::strip_surrounding_quotes(s.trim()))
            .filter(|s| !s.is_empty())
            .collect();
        Ok((class, columns))
    }

    /// Parses SET assignments: col1 = val1, col2 = val2
    /// Bare identifiers on the RHS are column references (`SET dst = src`).
    fn parse_set_assignments(input: &str) -> Result<Vec<(String, LiteralValue)>> {
        Self::split_quoted(input, ',')
            .iter()
            .map(|s| {
                let s = s.trim();
                let eq_pos = Self::find_unquoted(s, "=")
                    .ok_or_else(|| CoreError::InvalidArgument("expected '=' in SET".to_string()))?;
                let col = Self::strip_surrounding_quotes(safe_slice(s, 0, eq_pos).trim());
                let val = Self::parse_set_value(safe_slice_from(s, eq_pos + 1).trim())?;
                Ok((col, val))
            })
            .collect::<Result<Vec<_>>>()
    }

    /// Parses a SET RHS: quoted/number/null → literal; bare identifier → column ref.
    fn parse_set_value(s: &str) -> Result<LiteralValue> {
        let s = s.trim();
        // Quoted string / NULL / bool / number / array go through normal literal parsing.
        if s.starts_with('\'')
            || s.starts_with('[')
            || s.eq_ignore_ascii_case("NULL")
            || s.eq_ignore_ascii_case("TRUE")
            || s.eq_ignore_ascii_case("FALSE")
            || s.parse::<i64>().is_ok()
            || s.parse::<f64>().is_ok()
        {
            return Self::parse_literal(s);
        }
        // Bare identifier (possibly quoted with double quotes) -> column reference.
        //
        // Anything that is not a plain identifier (e.g. a function call like
        // `REPLACE(id, 'x', '')`) must be rejected: previously it fell through
        // to Column(), the executor looked up a column named "REPLACE(id,...)"
        // (which never exists) and wrote Null - silently destroying data while
        // reporting rows-updated success.
        let ident = Self::strip_surrounding_quotes(s);
        if ident.is_empty() {
            return Ok(LiteralValue::String(String::new()));
        }
        if !Self::is_plain_identifier(&ident) {
            return Err(CoreError::InvalidArgument(format!(
                "unsupported expression in SET: '{}' - only literals and plain column references are supported",
                s
            )));
        }
        Ok(LiteralValue::Column(ident.to_string()))
    }

    /// True when `s` is a plain identifier: letters, digits, underscore,
    /// and `.`/`:` separators for qualified names like `sembio.Protein`.
    fn is_plain_identifier(s: &str) -> bool {
        let mut chars = s.chars();
        match chars.next() {
            Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
            _ => return false,
        }
        chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == ':')
    }

    /// Promote a bare dotted identifier (e.g. `ca.source`) used as a WHERE RHS
    /// into a column reference so cross-table predicates compare columns instead
    /// of the literal text "ca.source". Single-quoted strings stay strings even
    /// when they contain dots; double-quoted names are SQL identifiers and are
    /// promoted too (the OntoQL layer round-trips column refs as `"a.b"`).
    /// Values without a dot (e.g. `GO:0005575`) stay strings.
    /// `value_src` is the pre-extraction RHS text (quotes are stripped before
    /// parsing, so quote detection must happen on this raw source).
    fn lit_to_col_ref(value_src: &str, lit: LiteralValue) -> LiteralValue {
        let src = value_src.trim_start();
        if src.starts_with('\'') || src.starts_with('[') {
            return lit;
        }
        if let LiteralValue::String(s) = &lit {
            if s.contains('.') && Self::is_plain_identifier(s) {
                return LiteralValue::Column(s.clone());
            }
        }
        lit
    }

    /// Simple matching paren finder (no quote handling needed for values).
    fn find_matching_paren_simple(input: &str) -> Result<usize> {
        let mut depth = 0;
        let mut in_quote: Option<char> = None;
        let mut iter = input.char_indices().peekable();
        while let Some((i, c)) = iter.next() {
            if let Some(q) = in_quote {
                if c == q {
                    if q == '\'' && iter.peek().map_or(false, |&(_, nc)| nc == '\'') {
                        iter.next();
                    } else {
                        in_quote = None;
                    }
                }
            } else {
                match c {
                    '\'' | '"' => in_quote = Some(c),
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            return Ok(i);
                        }
                    }
                    _ => {}
                }
            }
        }
        Err(CoreError::InvalidArgument(
            "unmatched parenthesis".to_string(),
        ))
    }

    fn parse_select(input: &str) -> Result<QueryAst> {
        // Use find_unquoted_ignore_ascii_case to skip FROM inside quoted strings
        let from_pos = find_unquoted_ignore_ascii_case(input, " FROM ")
            .or_else(|| find_unquoted_ignore_ascii_case(input, "\nFROM "))
            .ok_or_else(|| CoreError::InvalidArgument("expected 'FROM'".to_string()))?;

        let after_select = input[6..from_pos].trim(); // After "SELECT"

        // Check for DISTINCT keyword
        let (distinct, cols_str) = if starts_with_ignore_ascii_case(after_select, "DISTINCT") {
            (true, after_select[8..].trim())
        } else {
            (false, after_select)
        };

        let rest = safe_slice_from(input, from_pos + 6).trim();

        let columns = if cols_str == "*" {
            SelectColumns::All
        } else {
            SelectColumns::Columns(Self::parse_select_items(cols_str)?)
        };

        // Parse FROM clause: <table> [AS <alias>]
        let (from, from_alias, rest) = Self::parse_from_clause(rest)?;

        // Parse optional JOIN clauses
        let (joins, rest) = Self::parse_joins(&rest)?;

        // Parse optional WHERE
        let (filter, rest) = if starts_with_ignore_ascii_case(&rest, "WHERE") {
            let rest = rest[5..].trim();
            Self::parse_where(rest)?
        } else {
            (None, rest.to_string())
        };

        // Parse optional GROUP BY
        let rest_trimmed = rest.trim_start();
        let (group_by, rest) = if starts_with_ignore_ascii_case(rest_trimmed, "GROUP BY") {
            let pos = find_unquoted_ignore_ascii_case(&rest, "GROUP BY")
                .ok_or_else(|| CoreError::InvalidArgument("expected 'GROUP BY'".to_string()))?;
            let rest = safe_slice_from(&rest, pos + 8).trim();
            let (cols_str, rest) = Self::consume_until_keywords(
                rest,
                &["HAVING", "ORDER BY", "LIMIT", "FILL", "INTERPOLATE"],
            );
            // Quoted identifiers ("col") are identifier quoting, not part of the
            // name - the OntoQL round-trip emits GROUP BY cols quoted, and the
            // executor resolves against unquoted row keys.
            let columns: Vec<String> = cols_str
                .split(',')
                .map(|s| s.trim().trim_matches('"').to_string())
                .filter(|s| !s.is_empty())
                .collect();
            // Optional FILL(...) or bare INTERPOLATE for empty-bucket filling.
            let rest_trimmed = rest.trim_start();
            let (fill, rest) = if starts_with_ignore_ascii_case(rest_trimmed, "FILL") {
                let after = safe_slice_from(rest_trimmed, 4).trim_start();
                if !after.starts_with('(') {
                    return Err(CoreError::InvalidArgument(
                        "expected '(' after FILL".to_string(),
                    ));
                }
                // find_matching_paren_simple expects a string starting at '('.
                let close = Self::find_matching_paren_simple(after)?;
                let strat_str = safe_slice(&after, 1, close).trim();
                let strategy = Self::parse_fill_strategy(strat_str)?;
                (Some(strategy), safe_slice_from(after, close + 1).to_string())
            } else if starts_with_ignore_ascii_case(rest_trimmed, "INTERPOLATE") {
                (
                    Some(FillStrategy::Linear),
                    safe_slice_from(rest_trimmed, 11).to_string(),
                )
            } else {
                (None, rest.to_string())
            };
            (
                Some(GroupByClause {
                    columns,
                    fill,
                }),
                rest,
            )
        } else {
            (None, rest)
        };

        // Parse optional HAVING
        let rest_trimmed = rest.trim_start();
        let (having, rest) = if starts_with_ignore_ascii_case(rest_trimmed, "HAVING") {
            let pos = find_unquoted_ignore_ascii_case(&rest, "HAVING")
                .ok_or_else(|| CoreError::InvalidArgument("expected 'HAVING'".to_string()))?;
            let rest = safe_slice_from(&rest, pos + 6).trim();
            Self::parse_where(rest)?
        } else {
            (None, rest)
        };

        // Parse optional ORDER BY (multi-column)
        let rest_trimmed = rest.trim_start();
        let (order_by, rest) = if starts_with_ignore_ascii_case(rest_trimmed, "ORDER BY") {
            let start = find_unquoted_ignore_ascii_case(&rest, "ORDER BY")
                .ok_or_else(|| CoreError::InvalidArgument("expected 'ORDER BY'".to_string()))?;
            let (ob_str, rest) = Self::consume_until_keywords(
                safe_slice_from(&rest, start + 8).trim(),
                &["LIMIT", "OFFSET"],
            );
            let mut order_cols = Vec::new();
            for part in Self::split_quoted(ob_str.trim(), ',') {
                let part = part.trim();
                let (col, ascending) = if part.len() >= 5
                    && part[part.len() - 5..].eq_ignore_ascii_case(" DESC")
                {
                    (part[..part.len() - 5].trim().to_string(), false)
                } else if part.len() >= 4 && part[part.len() - 4..].eq_ignore_ascii_case(" ASC") {
                    (part[..part.len() - 4].trim().to_string(), true)
                } else {
                    (part.to_string(), true)
                };
                // Same identifier-quoting rule as GROUP BY columns.
                let col = col.trim_matches('"').to_string();
                if !col.is_empty() {
                    order_cols.push(OrderBy {
                        column: col,
                        ascending,
                    });
                }
            }
            (order_cols, rest.to_string())
        } else {
            (Vec::new(), rest.to_string())
        };

        // Parse optional LIMIT
        let rest_trimmed = rest.trim_start();
        let (limit, offset, _rest) = if starts_with_ignore_ascii_case(rest_trimmed, "LIMIT") {
            let start = find_unquoted_ignore_ascii_case(&rest, "LIMIT")
                .ok_or_else(|| CoreError::InvalidArgument("expected 'LIMIT'".to_string()))?;
            let after_limit = safe_slice_from(&rest, start + 5).trim();
            // Parse limit number (may be followed by OFFSET or end)
            let (num_str, after_num) = Self::parse_word(after_limit)?;
            let limit_val = num_str
                .parse::<usize>()
                .map_err(|_| CoreError::InvalidArgument("invalid LIMIT".to_string()))?;
            // Check for OFFSET
            let after_trimmed = after_num.trim_start();
            if starts_with_ignore_ascii_case(after_trimmed, "OFFSET") {
                let offset_str = after_num[6..].trim();
                let offset_val = offset_str
                    .parse::<usize>()
                    .map_err(|_| CoreError::InvalidArgument("invalid OFFSET".to_string()))?;
                (Some(limit_val), Some(offset_val), "".to_string())
            } else {
                (Some(limit_val), None, after_num.to_string())
            }
        } else {
            (None, None, rest)
        };

        Ok(QueryAst::Select {
            distinct,
            columns,
            from,
            from_alias,
            joins,
            filter,
            group_by,
            having,
            order_by,
            limit,
            offset,
        })
    }

    /// Parses `FROM <table> [AS <alias>]` and returns (table, alias, rest).
    /// Also supports subqueries: `FROM (GRAPH MATCH ...) [AS <alias>]`
    fn parse_from_clause(input: &str) -> Result<(String, Option<String>, String)> {
        let trimmed = input.trim();

        // Check for subquery: FROM (GRAPH MATCH ...) or FROM (SELECT ...)
        if trimmed.starts_with('(') {
            // Find matching closing parenthesis
            let mut depth = 0;
            let mut end = 0;
            for (i, ch) in trimmed.char_indices() {
                match ch {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            end = i;
                            break;
                        }
                    }
                    _ => {}
                }
            }

            if end == 0 {
                return Err(CoreError::InvalidArgument(
                    "unmatched '(' in FROM subquery".to_string(),
                ));
            }

            let inner = trimmed[1..end].trim();
            let rest = trimmed[end + 1..].trim();

            // Parse the subquery
            let subquery = Self::parse(inner)?;
            let subquery_json = serde_json::to_string(&subquery).map_err(|e| {
                CoreError::InvalidArgument(format!("failed to serialize subquery: {}", e))
            })?;

            // Check for alias
            let (alias, rest) = if starts_with_ignore_ascii_case(rest, "AS") {
                let rest = rest[2..].trim();
                let (alias, rest) = Self::parse_word(rest)?;
                (Some(alias), rest)
            } else if !rest.is_empty()
                && !starts_with_ignore_ascii_case(rest, "WHERE")
                && !starts_with_ignore_ascii_case(rest, "JOIN")
                && !starts_with_ignore_ascii_case(rest, "LEFT")
                && !starts_with_ignore_ascii_case(rest, "RIGHT")
                && !starts_with_ignore_ascii_case(rest, "FULL")
                && !starts_with_ignore_ascii_case(rest, "INNER")
                && !starts_with_ignore_ascii_case(rest, "ON")
                && !starts_with_ignore_ascii_case(rest, "GROUP")
                && !starts_with_ignore_ascii_case(rest, "HAVING")
                && !starts_with_ignore_ascii_case(rest, "ORDER")
                && !starts_with_ignore_ascii_case(rest, "LIMIT")
            {
                // Implicit alias
                let (alias, rest) = Self::parse_word(rest)?;
                (Some(alias), rest)
            } else {
                (None, rest.to_string())
            };

            // Return a special table name that encodes the subquery
            let table_name = format!("__subquery__:{}", subquery_json);
            return Ok((table_name, alias, rest));
        }

        let (table, rest) = Self::parse_word(input)?;

        if starts_with_ignore_ascii_case(&rest, "AS") {
            let rest = rest[2..].trim();
            let (alias, rest) = Self::parse_word(rest)?;
            Ok((table, Some(alias), rest))
        } else if !rest.is_empty()
            && !starts_with_ignore_ascii_case(&rest, "WHERE")
            && !starts_with_ignore_ascii_case(&rest, "JOIN")
            && !starts_with_ignore_ascii_case(&rest, "LEFT")
            && !starts_with_ignore_ascii_case(&rest, "RIGHT")
            && !starts_with_ignore_ascii_case(&rest, "FULL")
            && !starts_with_ignore_ascii_case(&rest, "INNER")
            && !starts_with_ignore_ascii_case(&rest, "ON")
            && !starts_with_ignore_ascii_case(&rest, "GROUP")
            && !starts_with_ignore_ascii_case(&rest, "HAVING")
            && !starts_with_ignore_ascii_case(&rest, "ORDER")
            && !starts_with_ignore_ascii_case(&rest, "LIMIT")
        {
            // Implicit alias: FROM Product p
            let (alias, rest) = Self::parse_word(&rest)?;
            Ok((table, Some(alias), rest))
        } else {
            Ok((table, None, rest))
        }
    }

    /// Parses zero or more `JOIN <table> [AS <alias>] ON <left> = <right>` clauses,
    /// plus comma-separated implicit cross joins (`FROM A, B WHERE ...`).
    fn parse_joins(input: &str) -> Result<(Vec<JoinClause>, String)> {
        let mut joins = Vec::new();
        let mut rest = input.to_string();

        loop {
            let trimmed = rest.trim();

            // Check for comma-separated implicit cross join
            if trimmed.starts_with(',') {
                let after_comma = trimmed[1..].trim();
                // Parse table name and optional alias
                let (table, alias, after_table) = Self::parse_from_clause(after_comma)?;
                // For comma joins, the ON condition is in WHERE — use a placeholder
                joins.push(JoinClause {
                    table,
                    alias,
                    on: JoinOn {
                        left: String::new(),
                        right: String::new(),
                    },
                    join_type: JoinType::Cross,
                });
                rest = after_table.to_string();
                continue;
            }

            // Detect join type
            let (join_type, skip_len) = if starts_with_ignore_ascii_case(trimmed, "LEFT OUTER JOIN")
            {
                (JoinType::Left, 15)
            } else if starts_with_ignore_ascii_case(trimmed, "LEFT JOIN") {
                (JoinType::Left, 10)
            } else if starts_with_ignore_ascii_case(trimmed, "RIGHT OUTER JOIN") {
                (JoinType::Right, 16)
            } else if starts_with_ignore_ascii_case(trimmed, "RIGHT JOIN") {
                (JoinType::Right, 11)
            } else if starts_with_ignore_ascii_case(trimmed, "FULL OUTER JOIN") {
                (JoinType::Full, 15)
            } else if starts_with_ignore_ascii_case(trimmed, "FULL JOIN") {
                (JoinType::Full, 10)
            } else if starts_with_ignore_ascii_case(trimmed, "INNER JOIN") {
                (JoinType::Inner, 11)
            } else if starts_with_ignore_ascii_case(trimmed, "JOIN") {
                (JoinType::Inner, 4)
            } else {
                break;
            };

            // Skip join keyword
            let after_join = rest[skip_len..].trim();

            // Parse table name and optional alias
            let (table, alias, after_table) = Self::parse_from_clause(after_join)?;

            // Parse ON
            if !starts_with_ignore_ascii_case(&after_table, "ON") {
                return Err(CoreError::InvalidArgument(
                    "expected 'ON' after JOIN table".to_string(),
                ));
            }
            let on_input = after_table[2..].trim();

            // Parse <left> = <right>
            let eq_pos = Self::find_unquoted(on_input, "=").ok_or_else(|| {
                CoreError::InvalidArgument("expected '=' in ON clause".to_string())
            })?;
            let left = Self::strip_identifier_quotes(safe_slice(on_input, 0, eq_pos).trim());
            let right_on = safe_slice_from(on_input, eq_pos + 1).trim();

            // Right side ends at WHERE/JOIN/ORDER/LIMIT or end of string
            let (right_raw, rest_after_on) = Self::consume_until_keywords(
                right_on,
                &[
                    "WHERE", "JOIN", "LEFT", "RIGHT", "FULL", "GROUP BY", "ORDER BY", "LIMIT",
                ],
            );
            let right = Self::strip_identifier_quotes(right_raw.trim());

            joins.push(JoinClause {
                table,
                alias,
                on: JoinOn { left, right },
                join_type,
            });

            rest = rest_after_on.to_string();
        }

        Ok((joins, rest))
    }

    /// Parses SELECT column list into SelectItems (columns and aggregates).
    fn parse_select_items(cols_str: &str) -> Result<Vec<SelectItem>> {
        let mut items = Vec::new();
        for part in Self::split_quoted(cols_str, ',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            // Check for CASE WHEN expression
            if starts_with_ignore_ascii_case(part, "CASE ")
                || starts_with_ignore_ascii_case(part, "CASE\n")
            {
                let case_expr = Self::parse_case_when(part)?;
                // Check for alias after END
                let expr = if let Some(end_pos) = find_ignore_ascii_case(part, " END") {
                    let after_end = safe_slice_from(part, end_pos + 4).trim();
                    let alias = if starts_with_ignore_ascii_case(after_end, "AS ") {
                        Some(after_end[3..].trim().to_string())
                    } else if !after_end.is_empty() {
                        Some(after_end.to_string())
                    } else {
                        None
                    };
                    SelectItem::Expression {
                        expr: case_expr,
                        alias,
                    }
                } else {
                    // No END found — treat the whole expression as-is
                    SelectItem::Expression {
                        expr: case_expr,
                        alias: None,
                    }
                };
                items.push(expr);
                continue;
            }

            // Check for window functions: ROW_NUMBER(), RANK(), etc. with OVER
            if Self::contains_window_function(part) {
                let window_expr = Self::parse_window_function(part)?;
                items.push(SelectItem::WindowFunction(window_expr));
                continue;
            }

            // Check for built-in functions: COALESCE, NULLIF, CONCAT, etc.
            let builtin_funcs = [
                "COALESCE",
                "NULLIF",
                "CONCAT",
                "SUBSTRING",
                "UPPER",
                "LOWER",
                "NOW",
                "LENGTH",
                "TRIM",
                "ABS",
                "ROUND",
                // Temporal (Phase 1): truncation / extraction / binning.
                "DATE_TRUNC",
                "DATE_PART",
                "EXTRACT",
                "DATE_BIN",
                "TIME_BUCKET",
                "DOWNSAMPLE",
                "TO_TIMESTAMP",
                "TO_CHAR",
                "TO_DATE",
                "DATE_ADD",
                "DATE_SUB",
                // Time-series (Phase 2): aggregation over column values.
                "TS_MEAN",
                "TS_STDDEV",
                "TS_MIN",
                "TS_MAX",
                "TS_COUNT",
                "TS_SUM",
                "TS_MEDIAN",
                "TS_PERCENTILE",
                "TS_ANOMALY_DETECT",
                "TS_DTW",
                // Time-series derived operators (Phase 3).
                "RATE",
                "INCREASE",
                "DERIVATIVE",
                "DELTA",
                "LAST_POINT",
                "LAST",
                "FIRST",
                // Rolling window aggregates (Phase 3).
                "ROLLING_MEAN",
                "ROLLING_SUM",
                "ROLLING_MIN",
                "ROLLING_MAX",
            ];
            let mut is_builtin = false;
            for func_name in &builtin_funcs {
                if starts_with_ignore_ascii_case(part, func_name)
                    && part.len() > func_name.len()
                    && part.as_bytes()[func_name.len()] == b'('
                {
                    // Split trailing alias: `FUNC(...) [AS] alias`.
                    let open = func_name.len();
                    let close =
                        Self::find_matching_paren_simple(safe_slice_from(part, open))? + open;
                    let tail = safe_slice_from(part, close + 1).trim();
                    let (fn_src, alias) = if tail.is_empty() {
                        (part.to_string(), None)
                    } else if starts_with_ignore_ascii_case(tail, "AS ") {
                        (safe_slice(part, 0, close + 1).to_string(), Some(tail[3..].trim().to_string()))
                    } else if tail.chars().all(|c| c.is_alphanumeric() || c == '_') {
                        (safe_slice(part, 0, close + 1).to_string(), Some(tail.to_string()))
                    } else {
                        // Arithmetic tail like `FUNC(a) + INTERVAL '1 h'` — not an alias.
                        (part.to_string(), None)
                    };
                    let value_expr = Self::parse_value_expr(&fn_src)?;
                    items.push(SelectItem::Expression {
                        expr: value_expr,
                        alias,
                    });
                    is_builtin = true;
                    break;
                }
            }
            if is_builtin {
                continue;
            }

            // Check for aggregate functions: COUNT, SUM, AVG, MIN, MAX
            let func = if starts_with_ignore_ascii_case(part, "COUNT(") {
                Some(AggregateFunc::Count)
            } else if starts_with_ignore_ascii_case(part, "SUM(") {
                Some(AggregateFunc::Sum)
            } else if starts_with_ignore_ascii_case(part, "AVG(") {
                Some(AggregateFunc::Avg)
            } else if starts_with_ignore_ascii_case(part, "MIN(") {
                Some(AggregateFunc::Min)
            } else if starts_with_ignore_ascii_case(part, "MAX(") {
                Some(AggregateFunc::Max)
            } else {
                None
            };

            if let Some(func) = func {
                // Extract argument: FUNC(arg)
                let open = part.find('(').ok_or_else(|| {
                    CoreError::InvalidArgument("expected '(' in aggregate".to_string())
                })?;
                let close = part.rfind(')').ok_or_else(|| {
                    CoreError::InvalidArgument("expected ')' in aggregate".to_string())
                })?;
                if open + 1 >= close {
                    return Err(CoreError::InvalidArgument(
                        "empty or malformed aggregate function".to_string(),
                    ));
                }
                let arg_raw = safe_slice(part, open + 1, close).trim().to_string();

                // Handle COUNT(DISTINCT col)
                let (arg, distinct) = if func == AggregateFunc::Count
                    && arg_raw.to_uppercase().starts_with("DISTINCT ")
                {
                    (arg_raw[9..].trim().to_string(), true)
                } else {
                    (arg_raw, false)
                };

                // Check for alias: ... AS alias
                let after = safe_slice_from(part, close + 1).trim();
                let alias = if starts_with_ignore_ascii_case(after, "AS") {
                    Some(after[2..].trim().to_string())
                } else if !after.is_empty() {
                    Some(after.to_string())
                } else {
                    None
                };

                items.push(SelectItem::Aggregate(AggregateExpr {
                    func,
                    arg,
                    alias,
                    distinct,
                }));
            } else {
                // Regular column, possibly with alias
                // Handle: `name`, `p.name`, `name as n`
                let (col, alias_part) =
                    if let Some(as_pos) = find_unquoted_ignore_ascii_case(part, " AS ") {
                        (
                            safe_slice(part, 0, as_pos).trim(),
                            Some(safe_slice_from(part, as_pos + 4).trim()),
                        )
                    } else {
                        (part, None)
                    };

                let col_str = col.to_string();
                if let Some(alias) = alias_part {
                    // Store as "col as alias" — executor will parse
                    items.push(SelectItem::Column(format!("{} as {}", col_str, alias)));
                } else {
                    items.push(SelectItem::Column(col_str));
                }
            }
        }
        Ok(items)
    }

    /// Check if the expression contains a window function (has OVER keyword).
    fn contains_window_function(input: &str) -> bool {
        // Window functions: ROW_NUMBER, RANK, DENSE_RANK, LAG, LEAD, etc.
        // Must have OVER keyword after the function call
        let window_funcs = [
            "ROW_NUMBER",
            "RANK",
            "DENSE_RANK",
            "LAG",
            "LEAD",
            "FIRST_VALUE",
            "LAST_VALUE",
            "NTH_VALUE",
        ];
        for func in &window_funcs {
            if find_ignore_ascii_case(input, func).is_some()
                && find_ignore_ascii_case(input, " OVER ").is_some()
            {
                return true;
            }
        }
        // Also check for aggregate OVER (e.g., SUM(x) OVER (...))
        if find_ignore_ascii_case(input, ") OVER ").is_some()
            || find_ignore_ascii_case(input, ")OVER ").is_some()
        {
            return true;
        }
        false
    }

    /// Parse a window function expression.
    fn parse_window_function(input: &str) -> Result<WindowExpr> {
        // Find OVER keyword
        let over_pos = find_unquoted_ignore_ascii_case(input, " OVER ").ok_or_else(|| {
            CoreError::InvalidArgument("expected 'OVER' in window function".to_string())
        })?;

        let func_part = safe_slice(input, 0, over_pos).trim();
        let after_over = safe_slice_from(input, over_pos + 6);

        // Parse function name and argument
        let (func, arg) = Self::parse_window_func_name(func_part)?;

        // Split trailing alias first so parse_window_spec sees only `(...)`.
        let close_paren = Self::find_matching_paren(after_over)?;
        let after = safe_slice_from(after_over, close_paren + 1).trim();
        let alias = if starts_with_ignore_ascii_case(after, "AS ") {
            Some(after[3..].trim().to_string())
        } else if !after.is_empty() {
            Some(after.to_string())
        } else {
            None
        };

        // Parse OVER clause
        let over = Self::parse_window_spec(safe_slice(after_over, 0, close_paren + 1))?;

        Ok(WindowExpr {
            func,
            arg,
            over,
            alias,
        })
    }

    /// Parse window function name and argument.
    fn parse_window_func_name(input: &str) -> Result<(WindowFunc, Option<String>)> {
        // Find the opening parenthesis
        let open = input.find('(').ok_or_else(|| {
            CoreError::InvalidArgument("expected '(' in window function".to_string())
        })?;
        let close = input.rfind(')').ok_or_else(|| {
            CoreError::InvalidArgument("expected ')' in window function".to_string())
        })?;

        if open >= close {
            return Err(CoreError::InvalidArgument(
                "malformed window function: '(' after ')'".to_string(),
            ));
        }
        let func_name = safe_slice(input, 0, open);
        let arg_str = safe_slice(input, open + 1, close).trim();
        let arg = if arg_str.is_empty() || arg_str == "*" {
            None
        } else {
            Some(arg_str.to_string())
        };

        let func = if func_name.eq_ignore_ascii_case("ROW_NUMBER") {
            WindowFunc::RowNumber
        } else if func_name.eq_ignore_ascii_case("RANK") {
            WindowFunc::Rank
        } else if func_name.eq_ignore_ascii_case("DENSE_RANK") {
            WindowFunc::DenseRank
        } else if func_name.eq_ignore_ascii_case("LAG") {
            WindowFunc::Lag
        } else if func_name.eq_ignore_ascii_case("LEAD") {
            WindowFunc::Lead
        } else if func_name.eq_ignore_ascii_case("FIRST_VALUE") {
            WindowFunc::FirstValue
        } else if func_name.eq_ignore_ascii_case("LAST_VALUE") {
            WindowFunc::LastValue
        } else if func_name.eq_ignore_ascii_case("NTH_VALUE") {
            WindowFunc::NthValue
        } else if func_name.eq_ignore_ascii_case("SUM") {
            WindowFunc::Sum
        } else if func_name.eq_ignore_ascii_case("AVG") {
            WindowFunc::Avg
        } else if func_name.eq_ignore_ascii_case("MIN") {
            WindowFunc::Min
        } else if func_name.eq_ignore_ascii_case("MAX") {
            WindowFunc::Max
        } else if func_name.eq_ignore_ascii_case("COUNT") {
            WindowFunc::Count
        } else {
            return Err(CoreError::InvalidArgument(format!(
                "unknown window function: {}",
                func_name
            )));
        };

        Ok((func, arg))
    }

    /// Parse window specification (OVER clause).
    fn parse_window_spec(input: &str) -> Result<WindowSpec> {
        let input = input.trim();

        // Remove outer parentheses
        let input = if input.starts_with('(') && input.ends_with(')') {
            input[1..input.len() - 1].trim()
        } else {
            input
        };

        let mut partition_by = Vec::new();
        let mut order_by = Vec::new();
        let mut frame = None;

        // Parse PARTITION BY
        if let Some(pb_pos) = find_unquoted_ignore_ascii_case(input, "PARTITION BY") {
            let pb_str = &safe_slice_from(input, pb_pos + 12).trim();
            let (pb_cols, remaining) =
                Self::consume_until_keywords(pb_str, &["ORDER BY", "ROWS", "RANGE"]);
            partition_by = pb_cols
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();

            // Parse ORDER BY from remaining
            if starts_with_ignore_ascii_case(remaining, "ORDER BY") {
                let ob_str = &remaining[8..].trim();
                order_by = Self::parse_window_order_by(ob_str)?;
            }
        } else if starts_with_ignore_ascii_case(input, "ORDER BY") {
            let ob_str = &input[8..].trim();
            order_by = Self::parse_window_order_by(ob_str)?;
        }

        // Parse frame specification
        if let Some(rows_pos) = find_unquoted_ignore_ascii_case(input, "ROWS") {
            frame = Some(Self::parse_window_frame(
                &input[rows_pos..],
                WindowFrameType::Rows,
            )?);
        } else if let Some(range_pos) = find_unquoted_ignore_ascii_case(input, "RANGE") {
            frame = Some(Self::parse_window_frame(
                &input[range_pos..],
                WindowFrameType::Range,
            )?);
        }

        Ok(WindowSpec {
            partition_by,
            order_by,
            frame,
        })
    }

    /// Parse ORDER BY columns in window specification.
    fn parse_window_order_by(input: &str) -> Result<Vec<WindowOrderBy>> {
        let mut result = Vec::new();
        let (ob_str, _) = Self::consume_until_keywords(input, &["ROWS", "RANGE"]);

        for part in ob_str.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let (col, ascending) = if ends_with_ignore_ascii_case(part, " DESC") {
                (part[..part.len() - 5].trim().to_string(), false)
            } else if ends_with_ignore_ascii_case(part, " ASC") {
                (part[..part.len() - 4].trim().to_string(), true)
            } else {
                (part.to_string(), true)
            };
            result.push(WindowOrderBy {
                column: col,
                ascending,
            });
        }

        Ok(result)
    }

    /// Parse a FILL strategy: NULL | PREVIOUS | LINEAR | <number>.
    fn parse_fill_strategy(input: &str) -> Result<FillStrategy> {
        let input = input.trim();
        if input.eq_ignore_ascii_case("NULL") {
            Ok(FillStrategy::Null)
        } else if input.eq_ignore_ascii_case("PREVIOUS") {
            Ok(FillStrategy::Previous)
        } else if input.eq_ignore_ascii_case("LINEAR") {
            Ok(FillStrategy::Linear)
        } else {
            input
                .parse::<f64>()
                .map(FillStrategy::Constant)
                .map_err(|_| {
                    CoreError::InvalidArgument(format!("invalid FILL strategy: {}", input))
                })
        }
    }

    /// Parse window frame specification.
    fn parse_window_frame(input: &str, frame_type: WindowFrameType) -> Result<WindowFrame> {
        // Short form without BETWEEN: `RANGE INTERVAL '5 minutes' PRECEDING`
        // (implicit AND CURRENT ROW).
        let between_pos = match find_unquoted_ignore_ascii_case(input, "BETWEEN") {
            Some(p) => p,
            None => {
                let mut rest = input.trim();
                if starts_with_ignore_ascii_case(rest, "ROWS") {
                    rest = safe_slice_from(rest, 4).trim_start();
                } else if starts_with_ignore_ascii_case(rest, "RANGE") {
                    rest = safe_slice_from(rest, 5).trim_start();
                }
                let start = Self::parse_frame_bound(rest)?;
                return Ok(WindowFrame {
                    frame_type,
                    start,
                    end: Some(WindowFrameBound::CurrentRow),
                });
            }
        };
        let frame_str = safe_slice_from(input, between_pos + 7).trim();

        // Find AND separator
        let and_pos = find_ignore_ascii_case(frame_str, " AND ").ok_or_else(|| {
            CoreError::InvalidArgument("expected 'AND' in window frame".to_string())
        })?;

        let start_str = safe_slice(frame_str, 0, and_pos).trim();
        let end_str = safe_slice_from(frame_str, and_pos + 5).trim();

        let start = Self::parse_frame_bound(start_str)?;
        let end = Some(Self::parse_frame_bound(end_str)?);

        Ok(WindowFrame {
            frame_type,
            start,
            end,
        })
    }

    /// Parse a window frame bound.
    fn parse_frame_bound(input: &str) -> Result<WindowFrameBound> {
        let input = input.trim();
        if input.eq_ignore_ascii_case("UNBOUNDED PRECEDING") {
            Ok(WindowFrameBound::UnboundedPreceding)
        } else if input.eq_ignore_ascii_case("UNBOUNDED FOLLOWING") {
            Ok(WindowFrameBound::UnboundedFollowing)
        } else if input.eq_ignore_ascii_case("CURRENT ROW") {
            Ok(WindowFrameBound::CurrentRow)
        } else if starts_with_ignore_ascii_case(input, "INTERVAL ") {
            // INTERVAL '<duration>' PRECEDING|FOLLOWING — time-based frame bound.
            let rest = input[9..].trim();
            let quoted = rest.trim_start();
            if !quoted.starts_with('\'') {
                return Err(CoreError::InvalidArgument(
                    "expected quoted duration after INTERVAL".to_string(),
                ));
            }
            let end_quote = quoted[1..]
                .find('\'')
                .ok_or_else(|| CoreError::InvalidArgument("unterminated INTERVAL".to_string()))?
                + 1;
            let dur_str = &quoted[1..end_quote];
            let ns = onto_core::time_series::Duration::parse(dur_str)
                .map(|d| d.0)
                .ok_or_else(|| {
                    CoreError::InvalidArgument(format!("invalid INTERVAL duration: {}", dur_str))
                })?;
            let tail = safe_slice_from(quoted, end_quote + 1).trim();
            if tail.eq_ignore_ascii_case("PRECEDING") {
                Ok(WindowFrameBound::PrecedingInterval(ns))
            } else if tail.eq_ignore_ascii_case("FOLLOWING") {
                Ok(WindowFrameBound::FollowingInterval(ns))
            } else {
                Err(CoreError::InvalidArgument(format!(
                    "invalid frame bound: {}",
                    input
                )))
            }
        } else if input.len() >= 9
            && safe_slice_from(input, input.len() - 9).eq_ignore_ascii_case("PRECEDING")
        {
            let n_str = safe_slice(input, 0, input.len() - 9).trim();
            let n = n_str
                .parse::<u64>()
                .map_err(|_| CoreError::InvalidArgument("invalid frame bound".to_string()))?;
            Ok(WindowFrameBound::Preceding(n))
        } else if input.len() >= 9
            && safe_slice_from(input, input.len() - 9).eq_ignore_ascii_case("FOLLOWING")
        {
            let n_str = safe_slice(input, 0, input.len() - 9).trim();
            let n = n_str
                .parse::<u64>()
                .map_err(|_| CoreError::InvalidArgument("invalid frame bound".to_string()))?;
            Ok(WindowFrameBound::Following(n))
        } else {
            Err(CoreError::InvalidArgument(format!(
                "invalid frame bound: {}",
                input
            )))
        }
    }

    /// Find matching closing parenthesis.
    fn find_matching_paren(input: &str) -> Result<usize> {
        let mut depth = 0;
        let mut in_quote: Option<char> = None;
        let mut iter = input.char_indices().peekable();
        while let Some((i, c)) = iter.next() {
            if let Some(q) = in_quote {
                if c == q {
                    // SQL-92: '' inside single-quoted string is an escaped quote
                    if q == '\'' && iter.peek().map_or(false, |&(_, nc)| nc == '\'') {
                        iter.next();
                    } else {
                        in_quote = None;
                    }
                }
            } else {
                match c {
                    '\'' | '"' => in_quote = Some(c),
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            return Ok(i);
                        }
                    }
                    _ => {}
                }
            }
        }
        Err(CoreError::InvalidArgument(
            "unmatched parenthesis".to_string(),
        ))
    }

    /// Consumes input until a keyword is found. Returns (consumed, remaining).
    fn consume_until_keywords<'a>(input: &'a str, keywords: &[&str]) -> (String, &'a str) {
        let mut earliest = input.len();

        for kw in keywords {
            if let Some(pos) = find_unquoted_ignore_ascii_case(input, kw) {
                if pos < earliest {
                    earliest = pos;
                }
            }
        }

        let consumed = safe_slice(input, 0, earliest).trim().to_string();
        let remaining = &input[earliest..];
        (consumed, remaining)
    }

    /// Parses: CREATE NGRAM INDEX ON <class> (<column>) — reuses the CREATE
    /// INDEX tail grammar.
    fn parse_create_ngram_index(input: &str) -> Result<QueryAst> {
        let rest = input["CREATE NGRAM INDEX".len()..].trim_start();
        match Self::parse_create_index(&format!("CREATE INDEX {rest}"))? {
            QueryAst::CreateIndex { class, column } => {
                Ok(QueryAst::CreateNgramIndex { class, column })
            }
            QueryAst::CreateCompositeIndex { .. } => Err(CoreError::InvalidArgument(
                "NGRAM index is single-column; use CREATE INDEX for composite".to_string(),
            )),
            _ => unreachable!(),
        }
    }

    /// Parses: CREATE INDEX ON <class> (<column>) or CREATE INDEX ON <class> (<col1>, <col2>)
    fn parse_create_index(input: &str) -> Result<QueryAst> {
        let on_pos = find_ignore_ascii_case(input, " ON ").ok_or_else(|| {
            CoreError::InvalidArgument("expected 'ON' after CREATE INDEX".to_string())
        })?;
        let rest = safe_slice_from(input, on_pos + 4).trim();

        // Find the parenthesized column(s)
        let paren_open = rest.find('(').ok_or_else(|| {
            CoreError::InvalidArgument("expected '(column)' in CREATE INDEX".to_string())
        })?;
        let class = safe_slice(rest, 0, paren_open).trim().to_string();
        let paren_close = rest.find(')').ok_or_else(|| {
            CoreError::InvalidArgument("expected ')' in CREATE INDEX".to_string())
        })?;
        let columns_str = safe_slice(rest, paren_open + 1, paren_close)
            .trim()
            .to_string();

        if class.is_empty() || columns_str.is_empty() {
            return Err(CoreError::InvalidArgument(
                "class and column cannot be empty in CREATE INDEX".to_string(),
            ));
        }

        // Check if multiple columns (composite index)
        let columns: Vec<String> = columns_str
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        if columns.len() > 1 {
            Ok(QueryAst::CreateCompositeIndex { class, columns })
        } else {
            let column = columns.into_iter().next().ok_or_else(|| {
                CoreError::InvalidArgument("expected column name in CREATE INDEX".to_string())
            })?;
            Ok(QueryAst::CreateIndex { class, column })
        }
    }

    /// Parses: DROP INDEX ON <class> (<column>)
    fn parse_drop_index(input: &str) -> Result<QueryAst> {
        let on_pos = find_ignore_ascii_case(input, " ON ").ok_or_else(|| {
            CoreError::InvalidArgument("expected 'ON' after DROP INDEX".to_string())
        })?;
        let rest = safe_slice_from(input, on_pos + 4).trim();

        let paren_open = rest.find('(').ok_or_else(|| {
            CoreError::InvalidArgument("expected '(column)' in DROP INDEX".to_string())
        })?;
        let class = safe_slice(rest, 0, paren_open).trim().to_string();
        let paren_close = rest
            .find(')')
            .ok_or_else(|| CoreError::InvalidArgument("expected ')' in DROP INDEX".to_string()))?;
        let column = safe_slice(rest, paren_open + 1, paren_close)
            .trim()
            .to_string();

        if class.is_empty() || column.is_empty() {
            return Err(CoreError::InvalidArgument(
                "class and column cannot be empty in DROP INDEX".to_string(),
            ));
        }

        Ok(QueryAst::DropIndex { class, column })
    }

    /// Parses: CREATE VECTOR INDEX ON <class> (<column>) METRIC <metric> DIMENSION <dim> [M <m>] [EF_CONSTRUCTION <ef>] [EF_SEARCH <ef>]
    fn parse_create_vector_index(input: &str) -> Result<QueryAst> {
        let on_pos = find_ignore_ascii_case(input, " ON ").ok_or_else(|| {
            CoreError::InvalidArgument("expected 'ON' after CREATE VECTOR INDEX".to_string())
        })?;
        let rest = safe_slice_from(input, on_pos + 4).trim();

        // Find the parenthesized column
        let paren_open = rest.find('(').ok_or_else(|| {
            CoreError::InvalidArgument("expected '(column)' in CREATE VECTOR INDEX".to_string())
        })?;
        let class = safe_slice(rest, 0, paren_open).trim().to_string();
        let paren_close = rest.find(')').ok_or_else(|| {
            CoreError::InvalidArgument("expected ')' in CREATE VECTOR INDEX".to_string())
        })?;
        let column = safe_slice(rest, paren_open + 1, paren_close)
            .trim()
            .to_string();

        if class.is_empty() || column.is_empty() {
            return Err(CoreError::InvalidArgument(
                "class and column cannot be empty in CREATE VECTOR INDEX".to_string(),
            ));
        }

        let after_paren = safe_slice_from(rest, paren_close + 1).trim();

        // Parse METRIC
        let metric = if let Some(pos) = find_ignore_ascii_case(after_paren, "METRIC") {
            let metric_str = safe_slice_from(after_paren, pos + 6).trim();
            let end = metric_str
                .find(|c: char| c.is_whitespace())
                .unwrap_or(metric_str.len());
            safe_slice(metric_str, 0, end).to_lowercase()
        } else {
            "cosine".to_string()
        };

        // Parse DIMENSION
        let dimension = if let Some(pos) = find_ignore_ascii_case(after_paren, "DIMENSION") {
            let dim_str = safe_slice_from(after_paren, pos + 9).trim();
            let end = dim_str
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(dim_str.len());
            safe_slice(dim_str, 0, end)
                .parse::<usize>()
                .map_err(|_| CoreError::InvalidArgument("invalid DIMENSION value".to_string()))?
        } else {
            return Err(CoreError::InvalidArgument(
                "DIMENSION is required in CREATE VECTOR INDEX".to_string(),
            ));
        };

        // Parse optional M
        let m = if let Some(pos) = find_ignore_ascii_case(after_paren, " M ") {
            let m_str = safe_slice_from(after_paren, pos + 3).trim();
            let end = m_str
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(m_str.len());
            safe_slice(m_str, 0, end).parse::<usize>().unwrap_or(16)
        } else {
            16
        };

        // Parse optional EF_CONSTRUCTION
        let ef_construction =
            if let Some(pos) = find_ignore_ascii_case(after_paren, "EF_CONSTRUCTION") {
                let ef_str = safe_slice_from(after_paren, pos + 15).trim();
                let end = ef_str
                    .find(|c: char| !c.is_ascii_digit())
                    .unwrap_or(ef_str.len());
                safe_slice(ef_str, 0, end).parse::<usize>().unwrap_or(200)
            } else {
                200
            };

        // Parse optional EF_SEARCH
        let ef_search = if let Some(pos) = find_ignore_ascii_case(after_paren, "EF_SEARCH") {
            let ef_str = safe_slice_from(after_paren, pos + 9).trim();
            let end = ef_str
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(ef_str.len());
            safe_slice(ef_str, 0, end).parse::<usize>().unwrap_or(100)
        } else {
            100
        };

        Ok(QueryAst::CreateVectorIndex {
            class,
            column,
            metric,
            dimension,
            m,
            ef_construction,
            ef_search,
        })
    }

    /// Parses: DROP VECTOR INDEX ON <class> (<column>)
    fn parse_drop_vector_index(input: &str) -> Result<QueryAst> {
        let on_pos = find_ignore_ascii_case(input, " ON ").ok_or_else(|| {
            CoreError::InvalidArgument("expected 'ON' after DROP VECTOR INDEX".to_string())
        })?;
        let rest = safe_slice_from(input, on_pos + 4).trim();

        let paren_open = rest.find('(').ok_or_else(|| {
            CoreError::InvalidArgument("expected '(column)' in DROP VECTOR INDEX".to_string())
        })?;
        let class = safe_slice(rest, 0, paren_open).trim().to_string();
        let paren_close = rest.find(')').ok_or_else(|| {
            CoreError::InvalidArgument("expected ')' in DROP VECTOR INDEX".to_string())
        })?;
        let column = safe_slice(rest, paren_open + 1, paren_close)
            .trim()
            .to_string();

        if class.is_empty() || column.is_empty() {
            return Err(CoreError::InvalidArgument(
                "class and column cannot be empty in DROP VECTOR INDEX".to_string(),
            ));
        }

        Ok(QueryAst::DropVectorIndex { class, column })
    }

    /// Parses: COMPACT VECTOR INDEX ON <class> (<column>)
    fn parse_compact_vector_index(input: &str) -> Result<QueryAst> {
        let on_pos = find_ignore_ascii_case(input, " ON ").ok_or_else(|| {
            CoreError::InvalidArgument("expected 'ON' after COMPACT VECTOR INDEX".to_string())
        })?;
        let rest = safe_slice_from(input, on_pos + 4).trim();

        let paren_open = rest.find('(').ok_or_else(|| {
            CoreError::InvalidArgument("expected '(column)' in COMPACT VECTOR INDEX".to_string())
        })?;
        let class = safe_slice(rest, 0, paren_open).trim().to_string();
        let paren_close = rest.find(')').ok_or_else(|| {
            CoreError::InvalidArgument("expected ')' in COMPACT VECTOR INDEX".to_string())
        })?;
        let column = safe_slice(rest, paren_open + 1, paren_close)
            .trim()
            .to_string();

        if class.is_empty() || column.is_empty() {
            return Err(CoreError::InvalidArgument(
                "class and column cannot be empty in COMPACT VECTOR INDEX".to_string(),
            ));
        }

        Ok(QueryAst::CompactVectorIndex { class, column })
    }

    /// Parses: VECTOR SEARCH ON <class> (<column>) QUERY [v1, v2, ...] TOP <k> [WHERE ...]
    fn parse_vector_search(input: &str) -> Result<QueryAst> {
        let on_pos = find_ignore_ascii_case(input, " ON ").ok_or_else(|| {
            CoreError::InvalidArgument("expected 'ON' after VECTOR SEARCH".to_string())
        })?;
        let rest = safe_slice_from(input, on_pos + 4).trim();

        // Find the parenthesized column
        let paren_open = rest.find('(').ok_or_else(|| {
            CoreError::InvalidArgument("expected '(column)' in VECTOR SEARCH".to_string())
        })?;
        let class = safe_slice(rest, 0, paren_open).trim().to_string();
        let paren_close = rest.find(')').ok_or_else(|| {
            CoreError::InvalidArgument("expected ')' in VECTOR SEARCH".to_string())
        })?;
        let column = safe_slice(rest, paren_open + 1, paren_close)
            .trim()
            .to_string();

        if class.is_empty() || column.is_empty() {
            return Err(CoreError::InvalidArgument(
                "class and column cannot be empty in VECTOR SEARCH".to_string(),
            ));
        }

        let after_paren = safe_slice_from(rest, paren_close + 1).trim();

        // Parse QUERY keyword
        let query_pos = find_ignore_ascii_case(after_paren, "QUERY").ok_or_else(|| {
            CoreError::InvalidArgument("expected 'QUERY' in VECTOR SEARCH".to_string())
        })?;
        let after_query = safe_slice_from(after_paren, query_pos + 5).trim();

        // Parse the vector: [v1, v2, ...]
        let bracket_open = after_query.find('[').ok_or_else(|| {
            CoreError::InvalidArgument("expected '[' for query vector".to_string())
        })?;
        let bracket_close = after_query.find(']').ok_or_else(|| {
            CoreError::InvalidArgument("expected ']' for query vector".to_string())
        })?;
        let vec_str = safe_slice(after_query, bracket_open + 1, bracket_close);
        let query_vector: Vec<f32> = vec_str
            .split(',')
            .map(|s| s.trim().parse::<f32>())
            .collect::<std::result::Result<Vec<f32>, _>>()
            .map_err(|_| CoreError::InvalidArgument("invalid vector element".to_string()))?;

        let after_vec = safe_slice_from(after_query, bracket_close + 1).trim();

        // Parse TOP <k>
        let top_pos = find_ignore_ascii_case(after_vec, "TOP").ok_or_else(|| {
            CoreError::InvalidArgument("expected 'TOP' in VECTOR SEARCH".to_string())
        })?;
        let after_top = safe_slice_from(after_vec, top_pos + 3).trim();
        let (top_str, mut remaining) = Self::parse_word(after_top)?;
        let top_k = top_str
            .parse::<usize>()
            .map_err(|_| CoreError::InvalidArgument("invalid TOP value".to_string()))?;

        // Parse optional EF <n> (ef_search override)
        let mut ef_search = None;
        if starts_with_ignore_ascii_case(&remaining, "EF") {
            let after_ef = safe_slice_from(&remaining, 2).trim();
            let (ef_str, rest) = Self::parse_word(after_ef)?;
            ef_search = Some(
                ef_str
                    .parse::<usize>()
                    .map_err(|_| CoreError::InvalidArgument("invalid EF value".to_string()))?,
            );
            remaining = rest;
        }

        // Parse optional WHERE
        let filter = if starts_with_ignore_ascii_case(&remaining, "WHERE") {
            Self::parse_where(remaining[5..].trim())?.0
        } else {
            None
        };

        Ok(QueryAst::VectorSearch {
            class,
            column,
            query_vector,
            top_k,
            ef_search,
            filter,
        })
    }

    fn parse_update(input: &str) -> Result<QueryAst> {
        let set_pos = find_ignore_ascii_case(input, " SET ")
            .ok_or_else(|| CoreError::InvalidArgument("expected 'SET'".to_string()))?;

        let class = input[6..set_pos].trim().to_string();
        let rest = &safe_slice_from(input, set_pos + 5);

        // Find WHERE position, respecting quotes
        let (set_part, filter_str) = if let Some(wp) = Self::find_unquoted(rest, " WHERE ") {
            (
                safe_slice(rest, 0, wp),
                Some(safe_slice_from(rest, wp + 7).trim()),
            )
        } else {
            (*rest, None)
        };

        // Optional LIMIT at end of WHERE (or after SET if no WHERE)
        let (filter_str, limit) = if let Some(fstr) = filter_str {
            if let Some(lp) = find_unquoted_ignore_ascii_case(fstr, " LIMIT ") {
                let lim_str = safe_slice_from(fstr, lp + 7).trim();
                let n: usize = lim_str
                    .parse()
                    .map_err(|_| CoreError::InvalidArgument("invalid LIMIT".to_string()))?;
                (Some(safe_slice(fstr, 0, lp).trim()), Some(n))
            } else {
                (Some(fstr), None)
            }
        } else {
            (None, None)
        };

        // Split assignments by comma, respecting quotes
        let assignments: Vec<(String, LiteralValue)> = Self::split_quoted(set_part, ',')
            .iter()
            .map(|s| {
                let s = s.trim();
                let eq_pos = Self::find_unquoted(s, "=")
                    .ok_or_else(|| CoreError::InvalidArgument("expected '=' in SET".to_string()))?;
                let col = Self::strip_surrounding_quotes(safe_slice(s, 0, eq_pos).trim());
                let val = Self::parse_set_value(safe_slice_from(s, eq_pos + 1).trim())?;
                Ok((col, val))
            })
            .collect::<Result<Vec<_>>>()?;

        let filter = if let Some(fstr) = filter_str {
            Self::parse_where(fstr)?.0
        } else {
            None
        };

        Ok(QueryAst::Update {
            class,
            assignments,
            filter,
            limit,
        })
    }

    /// Splits a string by a delimiter character, skipping delimiters inside quotes.
    fn split_quoted(input: &str, delim: char) -> Vec<String> {
        let mut parts = Vec::new();
        let mut current = String::new();
        let mut in_quote: Option<char> = None;
        let mut paren_depth = 0i32;
        let mut bracket_depth = 0i32; // Track square brackets for arrays

        let chars: Vec<char> = input.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if let Some(q) = in_quote {
                current.push(c);
                if c == q {
                    // SQL-92 escaping: '' inside a single-quoted string is a literal quote
                    if q == '\'' && i + 1 < chars.len() && chars[i + 1] == '\'' {
                        current.push(chars[i + 1]);
                        i += 1;
                    } else {
                        in_quote = None;
                    }
                }
            } else if c == '\'' || c == '"' {
                in_quote = Some(c);
                current.push(c);
            } else if c == '(' {
                paren_depth += 1;
                current.push(c);
            } else if c == ')' {
                paren_depth -= 1;
                current.push(c);
            } else if c == '[' {
                bracket_depth += 1;
                current.push(c);
            } else if c == ']' {
                bracket_depth -= 1;
                current.push(c);
            } else if c == delim && paren_depth == 0 && bracket_depth == 0 {
                parts.push(current.clone());
                current.clear();
            } else {
                current.push(c);
            }
            i += 1;
        }

        if !current.is_empty() {
            parts.push(current);
        }

        parts
    }

    fn parse_delete(input: &str) -> Result<QueryAst> {
        let from_pos = find_ignore_ascii_case(input, "FROM")
            .ok_or_else(|| CoreError::InvalidArgument("expected 'FROM'".to_string()))?;

        let rest = safe_slice_from(input, from_pos + 4).trim();
        let (class, rest) = Self::parse_word(rest)?;

        let filter = if starts_with_ignore_ascii_case(&rest, "WHERE") {
            Self::parse_where(rest[5..].trim())?.0
        } else {
            None
        };

        Ok(QueryAst::Delete { class, filter })
    }

    fn parse_match(input: &str) -> Result<QueryAst> {
        // MATCH (<var>: <Class>) [WHERE ...] RETURN ...
        let rest = input[5..].trim(); // Skip "MATCH"

        // Find parentheses for the pattern
        let open = rest
            .find('(')
            .ok_or_else(|| CoreError::InvalidArgument("expected '(' after MATCH".to_string()))?;
        let close = rest.find(')').ok_or_else(|| {
            CoreError::InvalidArgument("expected ')' in MATCH pattern".to_string())
        })?;

        if open + 1 >= close {
            return Err(CoreError::InvalidArgument(
                "empty or malformed MATCH pattern".to_string(),
            ));
        }
        let pattern = safe_slice(rest, open + 1, close).trim();

        // Parse pattern: <var>: <Class>
        let colon_pos = pattern.find(':').ok_or_else(|| {
            CoreError::InvalidArgument("expected ':' in MATCH pattern".to_string())
        })?;

        let variable = safe_slice(pattern, 0, colon_pos).trim().to_string();
        let class = safe_slice_from(pattern, colon_pos + 1).trim().to_string();

        let after = safe_slice_from(rest, close + 1).trim();

        // Parse optional WHERE
        let (filter, after) = if starts_with_ignore_ascii_case(after, "WHERE") {
            Self::parse_where(after[5..].trim())?
        } else {
            (None, after.to_string())
        };

        // Parse RETURN
        if !starts_with_ignore_ascii_case(&after, "RETURN") {
            return Err(CoreError::InvalidArgument(
                "expected 'RETURN' in MATCH".to_string(),
            ));
        }

        let return_str = after[6..].trim();
        let returns: Vec<String> = return_str
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        Ok(QueryAst::Match {
            variable,
            class,
            filter,
            returns,
        })
    }

    /// Finds a substring in the input, skipping over quoted sections.
    /// Returns the position of the first occurrence that is NOT inside quotes.
    fn find_unquoted(haystack: &str, needle: &str) -> Option<usize> {
        let mut in_quote: Option<char> = None;
        let bytes = haystack.as_bytes();
        let needle_bytes = needle.as_bytes();

        let mut i = 0;
        while i + needle_bytes.len() <= bytes.len() {
            let c = bytes[i] as char;

            if let Some(q) = in_quote {
                if c == q {
                    if q == '\'' && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        i += 1;
                    } else {
                        in_quote = None;
                    }
                }
            } else if c == '\'' || c == '"' {
                in_quote = Some(c);
            } else if bytes[i..].starts_with(needle_bytes) {
                return Some(i);
            }

            i += 1;
        }
        None
    }

    /// Strips surrounding quotes from an identifier if present.
    /// Handles both single and double quoted identifiers.
    fn strip_identifier_quotes(s: &str) -> String {
        if (s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')) {
            s[1..s.len() - 1].to_string()
        } else {
            s.to_string()
        }
    }

    /// Strips surrounding quotes from an identifier. Also handles bracket-quoted [id].
    fn strip_surrounding_quotes(s: &str) -> String {
        if s.starts_with('[') && s.ends_with(']') {
            s[1..s.len() - 1].to_string()
        } else {
            Self::strip_identifier_quotes(s)
        }
    }

    /// Splits a `NOT` suffix off the left-hand side of LIKE / BETWEEN / IN.
    ///
    /// The parser locates those operators by searching for `" LIKE "` etc., so
    /// `smiles NOT LIKE '%.%'` would otherwise take `"smiles NOT"` as the column
    /// name and match nothing. Returns `(column, negated)`.
    fn split_trailing_not(col_raw: &str) -> (String, bool) {
        let t = col_raw.trim_end();
        if let Some(pos) = t.rfind(char::is_whitespace) {
            let (head, tail) = t.split_at(pos);
            if tail.trim_start().eq_ignore_ascii_case("NOT") {
                return (head.trim_end().to_string(), true);
            }
        }
        (col_raw.trim().to_string(), false)
    }

    fn parse_where(input: &str) -> Result<(Option<FilterExpr>, String)> {
        let input = input.trim();

        // Handle parenthesized expressions: (expr)
        if input.starts_with('(') {
            // Find matching closing paren
            let mut depth = 0i32;
            let mut close_pos = None;
            for (i, c) in input.char_indices() {
                if c == '(' {
                    depth += 1;
                }
                if c == ')' {
                    depth -= 1;
                    if depth == 0 {
                        close_pos = Some(i);
                        break;
                    }
                }
            }
            if let Some(close) = close_pos {
                let inner = safe_slice(input, 1, close).trim();
                let remaining = safe_slice_from(input, close + 1).trim();
                // Parse the inner expression and chain with AND/OR if present
                let (inner_expr, _) = Self::parse_where(inner)?;
                if let Some(expr) = inner_expr {
                    return Self::wrap_chain(expr, remaining);
                }
            }
        }

        // Check for NOT (expr)
        if starts_with_ignore_ascii_case(input, "NOT ")
            || starts_with_ignore_ascii_case(input, "NOT(")
        {
            let not_len = if starts_with_ignore_ascii_case(input, "NOT(") {
                4
            } else {
                4
            };
            let rest = safe_slice_from(input, not_len).trim();
            if rest.starts_with('(') {
                // Find matching closing paren
                let mut depth = 0i32;
                let mut close_pos = None;
                for (i, c) in rest.char_indices() {
                    if c == '(' {
                        depth += 1;
                    }
                    if c == ')' {
                        depth -= 1;
                        if depth == 0 {
                            close_pos = Some(i);
                            break;
                        }
                    }
                }
                if let Some(close) = close_pos {
                    let inner = safe_slice(rest, 1, close).trim();
                    let remaining = safe_slice_from(rest, close + 1).trim();
                    let (inner_expr, _) = Self::parse_where(inner)?;
                    if let Some(expr) = inner_expr {
                        let expr = FilterExpr::Not(Box::new(expr));
                        return Self::wrap_chain(expr, remaining);
                    }
                }
            }
        }

        // Check for EXISTS (SELECT ...)
        if starts_with_ignore_ascii_case(input, "EXISTS")
            || starts_with_ignore_ascii_case(input, "NOT EXISTS")
        {
            let (exists_start, is_not) = if starts_with_ignore_ascii_case(input, "NOT EXISTS") {
                (10, true)
            } else {
                (6, false)
            };
            let rest = safe_slice_from(input, exists_start).trim();
            if rest.starts_with('(') {
                // Find matching closing paren
                let mut depth = 0i32;
                let mut close_pos = None;
                for (i, c) in rest.char_indices() {
                    if c == '(' {
                        depth += 1;
                    }
                    if c == ')' {
                        depth -= 1;
                        if depth == 0 {
                            close_pos = Some(i);
                            break;
                        }
                    }
                }
                if let Some(close) = close_pos {
                    let inner = safe_slice(rest, 1, close).trim();
                    let remaining = safe_slice_from(rest, close + 1).trim();
                    let subquery = Self::parse(inner)?;
                    let expr = if is_not {
                        FilterExpr::NotExists(Box::new(subquery))
                    } else {
                        FilterExpr::Exists(Box::new(subquery))
                    };
                    return Self::wrap_chain(expr, remaining);
                }
            }
        }

        // Check for IS NULL / IS NOT NULL: column IS [NOT] NULL
        if let Some(is_pos) = find_op_in_first_atom(input, " IS ") {
            let col_raw = safe_slice(input, 0, is_pos).trim();
            let col = Self::strip_identifier_quotes(col_raw);
            let rest = safe_slice_from(input, is_pos + 4).trim();
            if starts_with_ignore_ascii_case(rest, "NOT NULL") {
                let remaining = rest[8..].trim();
                let expr = FilterExpr::IsNotNull(col);
                return Self::wrap_chain(expr, remaining);
            } else if starts_with_ignore_ascii_case(rest, "NULL") {
                let remaining = rest[4..].trim();
                let expr = FilterExpr::IsNull(col);
                return Self::wrap_chain(expr, remaining);
            }
        }

        // Check for LIKE / NOT LIKE: column [NOT] LIKE 'pattern'
        if let Some(like_pos) = find_op_in_first_atom(input, " LIKE ") {
            let (col, negated) = Self::split_trailing_not(safe_slice(input, 0, like_pos));
            let col = Self::strip_identifier_quotes(&col);
            let rest = safe_slice_from(input, like_pos + 6).trim();
            let (pattern, remaining) = Self::extract_quoted_or_word(rest);
            let mut expr = FilterExpr::Like(col, pattern);
            if negated {
                expr = FilterExpr::Not(Box::new(expr));
            }
            return Self::wrap_chain(expr, &remaining);
        }

        // Check for BETWEEN / NOT BETWEEN: column [NOT] BETWEEN low AND high
        if let Some(between_pos) = find_op_in_first_atom(input, " BETWEEN ") {
            let (col, negated) = Self::split_trailing_not(safe_slice(input, 0, between_pos));
            let col = Self::strip_identifier_quotes(&col);
            let rest = safe_slice_from(input, between_pos + 9).trim();

            if let Some(and_pos) = find_unquoted_ignore_ascii_case(rest, " AND ") {
                let low_str = safe_slice(rest, 0, and_pos).trim();
                let high_rest = safe_slice_from(rest, and_pos + 5).trim();
                let (high_str, remaining) = Self::extract_quoted_or_word(high_rest);
                let low = Self::parse_literal(low_str)?;
                let high = Self::parse_literal(&high_str)?;
                let mut expr = FilterExpr::Between(col, low, high);
                if negated {
                    expr = FilterExpr::Not(Box::new(expr));
                }
                return Self::wrap_chain(expr, &remaining);
            }
        }

        // Check for IN / NOT IN: column [NOT] IN (val1, val2, ...) or ... IN (SELECT ...)
        if let Some(in_pos) = find_op_in_first_atom(input, " IN ") {
            let (col, negated) = Self::split_trailing_not(safe_slice(input, 0, in_pos));
            let col = Self::strip_identifier_quotes(&col);
            let rest = safe_slice_from(input, in_pos + 4).trim();
            if rest.starts_with('(') {
                // Find matching closing paren
                let mut depth = 0i32;
                let mut close_pos = None;
                for (i, c) in rest.char_indices() {
                    if c == '(' {
                        depth += 1;
                    }
                    if c == ')' {
                        depth -= 1;
                        if depth == 0 {
                            close_pos = Some(i);
                            break;
                        }
                    }
                }
                if let Some(close) = close_pos {
                    let inner = safe_slice(rest, 1, close).trim();
                    let remaining = safe_slice_from(rest, close + 1).trim();

                    // Check if it's a subquery
                    if starts_with_ignore_ascii_case(inner, "SELECT") {
                        let subquery = Self::parse(inner)?;
                        let mut expr = FilterExpr::InSubquery(col, Box::new(subquery));
                        if negated {
                            expr = FilterExpr::Not(Box::new(expr));
                        }
                        return Self::wrap_chain(expr, remaining);
                    }

                    // Otherwise, parse as value list
                    let values: Vec<LiteralValue> = inner
                        .split(',')
                        .map(|s| Self::parse_literal(s.trim()))
                        .collect::<Result<Vec<_>>>()?;
                    let mut expr = FilterExpr::In(col, values);
                    if negated {
                        expr = FilterExpr::Not(Box::new(expr));
                    }
                    return Self::wrap_chain(expr, remaining);
                }
            }
        }

        // ST_DISTANCE(col, ST_POINT(lon, lat)) < radius  — spatial-near
        if starts_with_ignore_ascii_case(input, "ST_DISTANCE") {
            if let Some((expr, rest)) = Self::parse_spatial_near(input)? {
                return Self::wrap_chain(expr, &rest);
            }
        }

        // Symbol operators: find the leftmost operator to handle AND/OR correctly.
        // We check all operators and pick the one with the smallest position.
        let operators: &[(&str, fn(String, LiteralValue) -> FilterExpr)] = &[
            (">=", FilterExpr::Gte),
            ("<=", FilterExpr::Lte),
            ("!=", FilterExpr::Ne),
            ("<>", FilterExpr::Ne),
            (">", FilterExpr::Gt),
            ("<", FilterExpr::Lt),
            ("=", FilterExpr::Eq),
        ];
        let mut best_op: Option<(usize, &str, fn(String, LiteralValue) -> FilterExpr)> = None;
        let atom_end = first_atom_end(input);
        for &(op_str, op_fn) in operators {
            if let Some(pos) = Self::find_unquoted(input, op_str) {
                // Only the first conjunct may own the comparison — otherwise
                // `x AND y = 1` would take `x AND y` as the column name.
                if pos < atom_end && (best_op.is_none() || pos < best_op.unwrap().0) {
                    best_op = Some((pos, op_str, op_fn));
                }
            }
        }
        if let Some((pos, op_str, op_fn)) = best_op {
            let col_raw = safe_slice(input, 0, pos).trim();
            // Strip surrounding quotes from column name if present
            let col = if (col_raw.starts_with('"') && col_raw.ends_with('"'))
                || (col_raw.starts_with('\'') && col_raw.ends_with('\''))
            {
                col_raw[1..col_raw.len() - 1].to_string()
            } else {
                col_raw.to_string()
            };
            let rest = safe_slice_from(input, pos + op_str.len()).trim();

            let (val_str, remaining) = Self::extract_quoted_or_word(rest);
            let val = Self::lit_to_col_ref(rest, Self::parse_literal(&val_str)?);
            let expr = op_fn(col, val);
            return Self::wrap_chain(expr, &remaining);
        }

        Err(CoreError::InvalidArgument(format!(
            "invalid WHERE clause: {}",
            input
        )))
    }

    /// Wraps an expression with AND/OR if the remaining text starts with AND/OR.
    /// AND binds tighter than OR: `a OR b AND c` → `a OR (b AND c)`.
    fn wrap_chain(expr: FilterExpr, remaining: &str) -> Result<(Option<FilterExpr>, String)> {
        let remaining = remaining.trim();
        if starts_with_ignore_ascii_case(remaining, "AND ") {
            let rest_after = &remaining[4..];
            // AND has higher precedence — parse the right operand as a single comparison,
            // then continue chaining (so a AND b OR c groups as (a AND b) OR c).
            let (right_atom, rest2) = Self::parse_where_atom(rest_after)?;
            if let Some(right_expr) = right_atom {
                let combined = FilterExpr::And(Box::new(expr), Box::new(right_expr));
                // Continue chaining at the same precedence level
                return Self::wrap_chain(combined, &rest2);
            }
            return Ok((Some(expr), rest2));
        } else if starts_with_ignore_ascii_case(remaining, "OR ") {
            let rest_after = &remaining[3..];
            // OR has lower precedence — parse the right operand as a full AND-chain,
            // so `a OR b AND c` groups the right side as `(b AND c)`.
            let (right, rest2) = Self::parse_where_and(rest_after)?;
            if let Some(right_expr) = right {
                let combined = FilterExpr::Or(Box::new(expr), Box::new(right_expr));
                // Continue chaining OR left-to-right: a OR b OR c → (a OR b) OR c
                return Self::wrap_chain(combined, &rest2);
            }
            return Ok((Some(expr), rest2));
        }
        Ok((Some(expr), remaining.to_string()))
    }

    /// Parse an AND-chain: one or more atoms joined by AND.
    /// Used as the higher-precedence layer: `a AND b AND c`.
    fn parse_where_and(input: &str) -> Result<(Option<FilterExpr>, String)> {
        let (mut left, mut rest) = Self::parse_where_atom(input)?;
        loop {
            rest = rest.trim().to_string();
            if starts_with_ignore_ascii_case(&rest, "AND ") {
                let after = &rest[4..];
                let (right, new_rest) = Self::parse_where_atom(after)?;
                if let Some(r) = right {
                    left = Some(FilterExpr::And(
                        Box::new(left.unwrap_or(FilterExpr::Eq(String::new(), LiteralValue::Null))),
                        Box::new(r),
                    ));
                }
                rest = new_rest;
            } else {
                break;
            }
        }
        Ok((left, rest))
    }

    /// Parse a single atom: a comparison, parenthesized expression, NOT, etc.
    /// Does NOT consume trailing AND/OR — that's handled by `wrap_chain` / `parse_where_and`.
    /// `ST_DISTANCE(col, ST_POINT(lon, lat)) < radius` (also `<=`, args swapped).
    /// Returns `None` when the text is ST_DISTANCE-shaped but not this pattern,
    /// so the caller can fall through to other syntax (or error later).
    fn parse_spatial_near(input: &str) -> Result<Option<(FilterExpr, String)>> {
        // Find the closing paren of ST_DISTANCE(...)
        let paren_start = match input.find('(') {
            Some(p) => p,
            None => return Ok(None),
        };
        let mut depth = 0i32;
        let mut close_pos = None;
        for (i, c) in input[paren_start..].char_indices() {
            let abs = paren_start + i;
            if c == '(' {
                depth += 1;
            } else if c == ')' {
                depth -= 1;
                if depth == 0 {
                    close_pos = Some(abs);
                    break;
                }
            }
        }
        let close = match close_pos {
            Some(c) => c,
            None => return Ok(None),
        };
        let inner = safe_slice(input, paren_start + 1, close).trim();
        let rest = safe_slice_from(input, close + 1).trim();

        // Comparison: < or <= radius
        let (op, after_op) = if let Some(r) = rest.strip_prefix("<=") {
            ("<=", r.trim_start())
        } else if let Some(r) = rest.strip_prefix('<') {
            ("<", r.trim_start())
        } else {
            return Ok(None);
        };
        let (radius_tok, remaining) = Self::extract_quoted_or_word(after_op);
        let radius = match Self::parse_literal(&radius_tok)? {
            LiteralValue::Int(n) => n as f64,
            LiteralValue::Float(n) => n,
            _ => return Ok(None),
        };
        if radius < 0.0 {
            return Ok(None);
        }
        let _ = op; // both < and <= become SpatialNear; exact predicate is
                    // re-checked after STIndex prefilter (conservative).

        // Split args at the top-level comma.
        let mut depth2 = 0i32;
        let mut comma = None;
        for (i, c) in inner.char_indices() {
            match c {
                '(' => depth2 += 1,
                ')' => depth2 -= 1,
                ',' if depth2 == 0 => {
                    comma = Some(i);
                    break;
                }
                _ => {}
            }
        }
        let comma = match comma {
            Some(c) => c,
            None => return Ok(None),
        };
        let a = safe_slice(inner, 0, comma).trim();
        let b = safe_slice_from(inner, comma + 1).trim();

        let (column, lon, lat) = match (
            Self::try_parse_st_point(a),
            Self::try_parse_st_point(b),
        ) {
            (None, Some((lon, lat))) => {
                // ST_DISTANCE(col, ST_POINT(lon, lat))
                let col = Self::strip_identifier_quotes(a);
                if col.is_empty() {
                    return Ok(None);
                }
                (col, lon, lat)
            }
            (Some((lon, lat)), None) => {
                // ST_DISTANCE(ST_POINT(lon, lat), col)
                let col = Self::strip_identifier_quotes(b);
                if col.is_empty() {
                    return Ok(None);
                }
                (col, lon, lat)
            }
            _ => return Ok(None),
        };

        Ok(Some((
            FilterExpr::SpatialNear {
                column,
                lon,
                lat,
                radius_m: radius,
            },
            remaining.to_string(),
        )))
    }

    /// Parse `ST_POINT(lon, lat)` → `(lon, lat)`. Returns None if not that shape.
    fn try_parse_st_point(s: &str) -> Option<(f64, f64)> {
        let s = s.trim();
        if !starts_with_ignore_ascii_case(s, "ST_POINT") {
            return None;
        }
        let open = s.find('(')?;
        let close = s.rfind(')')?;
        if close <= open {
            return None;
        }
        let inner = safe_slice(s, open + 1, close);
        let mut parts = inner.split(',');
        let lon_tok = parts.next()?.trim();
        let lat_tok = parts.next()?.trim();
        if parts.next().is_some() {
            return None;
        }
        let lon = Self::parse_literal(lon_tok).ok()?;
        let lat = Self::parse_literal(lat_tok).ok()?;
        let lon = match lon {
            LiteralValue::Int(n) => n as f64,
            LiteralValue::Float(n) => n,
            _ => return None,
        };
        let lat = match lat {
            LiteralValue::Int(n) => n as f64,
            LiteralValue::Float(n) => n,
            _ => return None,
        };
        Some((lon, lat))
    }

    fn parse_where_atom(input: &str) -> Result<(Option<FilterExpr>, String)> {
        let input = input.trim();

        // ST_DISTANCE(col, ST_POINT(lon, lat)) < radius  — spatial-near
        if starts_with_ignore_ascii_case(input, "ST_DISTANCE") {
            if let Some((expr, rest)) = Self::parse_spatial_near(input)? {
                return Ok((Some(expr), rest));
            }
        }

        // Handle parenthesized expressions: (expr)
        if input.starts_with('(') {
            let mut depth = 0i32;
            let mut close_pos = None;
            for (i, c) in input.char_indices() {
                if c == '(' {
                    depth += 1;
                }
                if c == ')' {
                    depth -= 1;
                    if depth == 0 {
                        close_pos = Some(i);
                        break;
                    }
                }
            }
            if let Some(close) = close_pos {
                let inner = safe_slice(input, 1, close).trim();
                let remaining = safe_slice_from(input, close + 1).trim();
                // Parse the inner expression with full precedence
                let (inner_expr, _) = Self::parse_where(inner)?;
                if let Some(expr) = inner_expr {
                    return Ok((Some(expr), remaining.to_string()));
                }
            }
        }

        // Check for NOT (expr)
        if starts_with_ignore_ascii_case(input, "NOT ")
            || starts_with_ignore_ascii_case(input, "NOT(")
        {
            let not_len = if starts_with_ignore_ascii_case(input, "NOT(") {
                4
            } else {
                4
            };
            let rest = safe_slice_from(input, not_len).trim();
            if rest.starts_with('(') {
                let mut depth = 0i32;
                let mut close_pos = None;
                for (i, c) in rest.char_indices() {
                    if c == '(' {
                        depth += 1;
                    }
                    if c == ')' {
                        depth -= 1;
                        if depth == 0 {
                            close_pos = Some(i);
                            break;
                        }
                    }
                }
                if let Some(close) = close_pos {
                    let inner = safe_slice(rest, 1, close).trim();
                    let remaining = safe_slice_from(rest, close + 1).trim();
                    let (inner_expr, _) = Self::parse_where(inner)?;
                    if let Some(expr) = inner_expr {
                        return Ok((Some(FilterExpr::Not(Box::new(expr))), remaining.to_string()));
                    }
                }
            }
        }

        // Check for EXISTS (SELECT ...)
        if starts_with_ignore_ascii_case(input, "EXISTS")
            || starts_with_ignore_ascii_case(input, "NOT EXISTS")
        {
            let (exists_start, is_not) = if starts_with_ignore_ascii_case(input, "NOT EXISTS") {
                (10, true)
            } else {
                (6, false)
            };
            let rest = safe_slice_from(input, exists_start).trim();
            if rest.starts_with('(') {
                let mut depth = 0i32;
                let mut close_pos = None;
                for (i, c) in rest.char_indices() {
                    if c == '(' {
                        depth += 1;
                    }
                    if c == ')' {
                        depth -= 1;
                        if depth == 0 {
                            close_pos = Some(i);
                            break;
                        }
                    }
                }
                if let Some(close) = close_pos {
                    let inner = safe_slice(rest, 1, close).trim();
                    let remaining = safe_slice_from(rest, close + 1).trim();
                    let subquery = Self::parse(inner)?;
                    let expr = if is_not {
                        FilterExpr::NotExists(Box::new(subquery))
                    } else {
                        FilterExpr::Exists(Box::new(subquery))
                    };
                    return Ok((Some(expr), remaining.to_string()));
                }
            }
        }

        // Check for IS NULL / IS NOT NULL: column IS [NOT] NULL
        if let Some(is_pos) = find_op_in_first_atom(input, " IS ") {
            let col_raw = safe_slice(input, 0, is_pos).trim();
            let col = Self::strip_identifier_quotes(col_raw);
            let rest = safe_slice_from(input, is_pos + 4).trim();
            if starts_with_ignore_ascii_case(rest, "NOT NULL") {
                let remaining = rest[8..].trim();
                return Ok((Some(FilterExpr::IsNotNull(col)), remaining.to_string()));
            } else if starts_with_ignore_ascii_case(rest, "NULL") {
                let remaining = rest[4..].trim();
                return Ok((Some(FilterExpr::IsNull(col)), remaining.to_string()));
            }
        }

        // Check for LIKE / NOT LIKE: column [NOT] LIKE 'pattern'
        if let Some(like_pos) = find_op_in_first_atom(input, " LIKE ") {
            let (col, negated) = Self::split_trailing_not(safe_slice(input, 0, like_pos));
            let col = Self::strip_identifier_quotes(&col);
            let rest = safe_slice_from(input, like_pos + 6).trim();
            let (pattern, remaining) = Self::extract_quoted_or_word(rest);
            let mut expr = FilterExpr::Like(col, pattern);
            if negated {
                expr = FilterExpr::Not(Box::new(expr));
            }
            return Ok((Some(expr), remaining));
        }

        // Check for BETWEEN / NOT BETWEEN: column [NOT] BETWEEN low AND high
        if let Some(between_pos) = find_op_in_first_atom(input, " BETWEEN ") {
            let (col, negated) = Self::split_trailing_not(safe_slice(input, 0, between_pos));
            let col = Self::strip_identifier_quotes(&col);
            let rest = safe_slice_from(input, between_pos + 9).trim();

            if let Some(and_pos) = find_unquoted_ignore_ascii_case(rest, " AND ") {
                let low_str = safe_slice(rest, 0, and_pos).trim();
                let high_rest = safe_slice_from(rest, and_pos + 5).trim();
                let (high_str, remaining) = Self::extract_quoted_or_word(high_rest);
                let low = Self::parse_literal(low_str)?;
                let high = Self::parse_literal(&high_str)?;
                let mut expr = FilterExpr::Between(col, low, high);
                if negated {
                    expr = FilterExpr::Not(Box::new(expr));
                }
                return Ok((Some(expr), remaining));
            }
        }

        // Check for IN / NOT IN: column [NOT] IN (val1, val2, ...) or ... IN (SELECT ...)
        if let Some(in_pos) = find_op_in_first_atom(input, " IN ") {
            let (col, negated) = Self::split_trailing_not(safe_slice(input, 0, in_pos));
            let col = Self::strip_identifier_quotes(&col);
            let rest = safe_slice_from(input, in_pos + 4).trim();
            if rest.starts_with('(') {
                let mut depth = 0i32;
                let mut close_pos = None;
                for (i, c) in rest.char_indices() {
                    if c == '(' {
                        depth += 1;
                    }
                    if c == ')' {
                        depth -= 1;
                        if depth == 0 {
                            close_pos = Some(i);
                            break;
                        }
                    }
                }
                if let Some(close) = close_pos {
                    let inner = safe_slice(rest, 1, close).trim();
                    let remaining = safe_slice_from(rest, close + 1).trim();

                    // Check if it's a subquery
                    if starts_with_ignore_ascii_case(inner, "SELECT") {
                        let subquery = Self::parse(inner)?;
                        let mut expr = FilterExpr::InSubquery(col, Box::new(subquery));
                        if negated {
                            expr = FilterExpr::Not(Box::new(expr));
                        }
                        return Ok((Some(expr), remaining.to_string()));
                    }

                    // Otherwise, parse as value list
                    let values: Vec<LiteralValue> = inner
                        .split(',')
                        .map(|s| Self::parse_literal(s.trim()))
                        .collect::<Result<Vec<_>>>()?;
                    let mut expr = FilterExpr::In(col, values);
                    if negated {
                        expr = FilterExpr::Not(Box::new(expr));
                    }
                    return Ok((Some(expr), remaining.to_string()));
                }
            }
        }

        // Symbol operators: find the leftmost operator to handle AND/OR correctly.
        let operators: &[(&str, fn(String, LiteralValue) -> FilterExpr)] = &[
            (">=", FilterExpr::Gte),
            ("<=", FilterExpr::Lte),
            ("!=", FilterExpr::Ne),
            ("<>", FilterExpr::Ne),
            (">", FilterExpr::Gt),
            ("<", FilterExpr::Lt),
            ("=", FilterExpr::Eq),
        ];
        let mut best_op: Option<(usize, &str, fn(String, LiteralValue) -> FilterExpr)> = None;
        let atom_end = first_atom_end(input);
        for &(op_str, op_fn) in operators {
            if let Some(pos) = Self::find_unquoted(input, op_str) {
                // Only the first conjunct may own the comparison — otherwise
                // `x AND y = 1` would take `x AND y` as the column name.
                if pos < atom_end && (best_op.is_none() || pos < best_op.unwrap().0) {
                    best_op = Some((pos, op_str, op_fn));
                }
            }
        }
        if let Some((pos, op_str, op_fn)) = best_op {
            let col_raw = safe_slice(input, 0, pos).trim();
            let col = Self::strip_identifier_quotes(col_raw);
            let rest = safe_slice_from(input, pos + op_str.len()).trim();

            let (val_str, remaining) = Self::extract_quoted_or_word(rest);
            let val = Self::lit_to_col_ref(rest, Self::parse_literal(&val_str)?);
            let expr = op_fn(col, val);
            return Ok((Some(expr), remaining));
        }

        Err(CoreError::InvalidArgument(format!(
            "invalid WHERE clause: {}",
            input
        )))
    }

    /// Extracts a value from the start of input. Handles quoted strings and bare words.
    /// Returns (value_string, remaining_input).
    fn extract_quoted_or_word(input: &str) -> (String, String) {
        let input = input.trim();
        if input.starts_with('\'') || input.starts_with('"') {
            let quote = input.as_bytes()[0] as char;
            if let Some(end) = safe_slice_from(input, 1).find(quote) {
                return (
                    safe_slice(input, 1, 1 + end).to_string(),
                    safe_slice_from(input, end + 2).trim().to_string(),
                );
            }
        }
        let end = input
            .find(|c: char| c.is_whitespace() || c == ';' || c == ',')
            .unwrap_or(input.len());
        (
            safe_slice(input, 0, end).to_string(),
            safe_slice_from(input, end).trim().to_string(),
        )
    }

    /// Parse CREATE [DATATYPE|OBJECT] PROPERTY <name> DOMAIN <class> RANGE <type> [REQUIRED] [MULTI_VALUED]
    fn parse_create_ontology_property(input: &str) -> Result<QueryAst> {
        let rest = if starts_with_ignore_ascii_case(input, "CREATE DATATYPE PROPERTY") {
            &input["CREATE DATATYPE PROPERTY".len()..]
        } else if starts_with_ignore_ascii_case(input, "CREATE OBJECT PROPERTY") {
            &input["CREATE OBJECT PROPERTY".len()..]
        } else {
            &input["CREATE PROPERTY".len()..]
        };
        let rest = rest.trim_start();
        let (name, rest) = Self::extract_quoted_or_word(rest);
        if name.is_empty() {
            return Err(CoreError::InvalidArgument(
                "missing property name in CREATE PROPERTY".to_string(),
            ));
        }
        let (domain, range, tail) = Self::parse_property_domain_range(&rest)?;
        let range = range.ok_or_else(|| {
            CoreError::InvalidArgument("expected RANGE <type> in CREATE PROPERTY".to_string())
        })?;
        let required = find_ignore_ascii_case(&tail, "REQUIRED").is_some();
        let multi_valued = find_ignore_ascii_case(&tail, "MULTI_VALUED").is_some();
        let is_functional = find_ignore_ascii_case(&tail, "FUNCTIONAL").is_some();
        let is_symmetric = find_ignore_ascii_case(&tail, "SYMMETRIC").is_some();
        let is_transitive = find_ignore_ascii_case(&tail, "TRANSITIVE").is_some();
        let inverse_of = Self::extract_inverse_of(&tail);
        Ok(QueryAst::CreateOntologyProperty {
            name,
            domain,
            range,
            required,
            multi_valued,
            inverse_of,
            is_functional,
            is_symmetric,
            is_transitive,
        })
    }

    /// Parse ALTER PROPERTY <name> DOMAIN <class> [RANGE <type>] [REQUIRED]
    /// [CHARACTERISTICS] [FUNCTIONAL] [SYMMETRIC] [TRANSITIVE] [INVERSE OF <name>]
    fn parse_alter_ontology_property(input: &str) -> Result<QueryAst> {
        let rest = input["ALTER PROPERTY".len()..].trim_start();
        let (name, rest) = Self::extract_quoted_or_word(rest);
        if name.is_empty() {
            return Err(CoreError::InvalidArgument(
                "missing property name in ALTER PROPERTY".to_string(),
            ));
        }
        let (domain, range, tail) = Self::parse_property_domain_range(&rest)?;
        // Optional readability marker; the bare keywords are accepted either way.
        let tail = tail.trim_start();
        let tail = if find_ignore_ascii_case(tail, "CHARACTERISTICS") == Some(0) {
            safe_slice_from(tail, "CHARACTERISTICS".len())
                .trim_start()
                .to_string()
        } else {
            tail.to_string()
        };
        let required = find_ignore_ascii_case(&tail, "REQUIRED").is_some();
        let is_functional = find_ignore_ascii_case(&tail, "FUNCTIONAL").is_some();
        let is_symmetric = find_ignore_ascii_case(&tail, "SYMMETRIC").is_some();
        let is_transitive = find_ignore_ascii_case(&tail, "TRANSITIVE").is_some();
        let inverse_of = Self::extract_inverse_of(&tail);
        if range.is_none()
            && !required
            && !is_functional
            && !is_symmetric
            && !is_transitive
            && inverse_of.is_none()
        {
            return Err(CoreError::InvalidArgument(
                "ALTER PROPERTY requires RANGE and/or a characteristic change".to_string(),
            ));
        }
        Ok(QueryAst::AlterOntologyProperty {
            name,
            domain,
            range,
            required,
            inverse_of,
            is_functional,
            is_symmetric,
            is_transitive,
        })
    }

    /// Extracts the identifier following an `INVERSE OF <name>` clause.
    fn extract_inverse_of(input: &str) -> Option<String> {
        let pos = find_ignore_ascii_case(input, "INVERSE OF")?;
        let after = safe_slice_from(input, pos + "INVERSE OF".len()).trim_start();
        let (name, _) = Self::extract_quoted_or_word(after);
        if name.is_empty() {
            None
        } else {
            Some(name)
        }
    }

    /// Extracts the `DOMAIN <class> [RANGE <type>]` tail shared by property DDL.
    /// Returns (domain, range, remaining_input); range is None when absent.
    fn parse_property_domain_range(input: &str) -> Result<(String, Option<String>, String)> {
        let input = input.trim_start();
        if find_ignore_ascii_case(input, "DOMAIN") != Some(0) {
            return Err(CoreError::InvalidArgument(
                "expected DOMAIN <class> in property DDL".to_string(),
            ));
        }
        let input = input[6..].trim_start();
        let (domain, input) = Self::extract_quoted_or_word(input);
        if domain.is_empty() {
            return Err(CoreError::InvalidArgument(
                "missing DOMAIN class in property DDL".to_string(),
            ));
        }
        let input = input.trim_start();
        if find_ignore_ascii_case(input, "RANGE") != Some(0) {
            return Ok((domain, None, input.to_string()));
        }
        let input = input[5..].trim_start();
        let (range, rest) = Self::extract_quoted_or_word(input);
        if range.is_empty() {
            return Err(CoreError::InvalidArgument(
                "missing RANGE type in property DDL".to_string(),
            ));
        }
        Ok((domain, Some(range), rest))
    }

    /// Parse ALTER ONTOLOGY <name> ADD CLASS <class> [SUBCLASS OF <parent>]
    ///              | ALTER ONTOLOGY <name> ADD PROPERTY <prop> DOMAIN <class> RANGE <type>
    fn parse_alter_ontology(input: &str) -> Result<QueryAst> {
        let rest = input["ALTER ONTOLOGY".len()..].trim_start();
        let (ontology, rest) = Self::extract_quoted_or_word(rest);
        if ontology.is_empty() {
            return Err(CoreError::InvalidArgument(
                "missing ontology name in ALTER ONTOLOGY".to_string(),
            ));
        }
        let rest = rest.trim_start();
        if find_ignore_ascii_case(rest, "ADD") != Some(0) {
            return Err(CoreError::InvalidArgument(
                "expected ADD after ALTER ONTOLOGY <name>".to_string(),
            ));
        }
        let rest = safe_slice_from(rest, "ADD".len()).trim_start();

        if find_ignore_ascii_case(rest, "CLASS") == Some(0) {
            let after = safe_slice_from(rest, "CLASS".len()).trim_start();
            let (class, rest) = Self::extract_quoted_or_word(after);
            if class.is_empty() {
                return Err(CoreError::InvalidArgument(
                    "missing class name after ADD CLASS".to_string(),
                ));
            }
            let rest = rest.trim_start();
            let parent = if find_ignore_ascii_case(rest, "SUBCLASS OF") == Some(0) {
                let after = safe_slice_from(rest, "SUBCLASS OF".len()).trim_start();
                let (p, _) = Self::extract_quoted_or_word(after);
                if p.is_empty() {
                    return Err(CoreError::InvalidArgument(
                        "missing parent after SUBCLASS OF".to_string(),
                    ));
                }
                Some(p)
            } else {
                None
            };
            return Ok(QueryAst::AlterOntologyAddClass {
                ontology,
                class,
                parent,
            });
        }

        if find_ignore_ascii_case(rest, "PROPERTY") == Some(0) {
            let after = safe_slice_from(rest, "PROPERTY".len()).trim_start();
            let (property, rest) = Self::extract_quoted_or_word(after);
            if property.is_empty() {
                return Err(CoreError::InvalidArgument(
                    "missing property name after ADD PROPERTY".to_string(),
                ));
            }
            let rest = rest.trim_start();
            if find_ignore_ascii_case(rest, "DOMAIN") != Some(0) {
                return Err(CoreError::InvalidArgument(
                    "expected DOMAIN after ADD PROPERTY <name>".to_string(),
                ));
            }
            let after = safe_slice_from(rest, "DOMAIN".len()).trim_start();
            let (domain, rest) = Self::extract_quoted_or_word(after);
            if domain.is_empty() {
                return Err(CoreError::InvalidArgument(
                    "missing domain class after DOMAIN".to_string(),
                ));
            }
            let rest = rest.trim_start();
            if find_ignore_ascii_case(rest, "RANGE") != Some(0) {
                return Err(CoreError::InvalidArgument(
                    "expected RANGE after DOMAIN <class>".to_string(),
                ));
            }
            let after = safe_slice_from(rest, "RANGE".len()).trim_start();
            let (range, _) = Self::extract_quoted_or_word(after);
            if range.is_empty() {
                return Err(CoreError::InvalidArgument(
                    "missing range type after RANGE".to_string(),
                ));
            }
            return Ok(QueryAst::AlterOntologyAddProperty {
                ontology,
                property,
                domain,
                range,
            });
        }

        Err(CoreError::InvalidArgument(
            "expected ADD CLASS or ADD PROPERTY after ALTER ONTOLOGY <name>".to_string(),
        ))
    }

    /// Parse ALTER CLASS <name> EXTENDS <parent>
    ///              | ALTER CLASS <name> DISJOINT WITH <other>
    ///              | ALTER CLASS <name> UNIQUE (col1, col2, ...)
    ///              | ALTER CLASS <name> RESTRICT <axiom>
    fn parse_alter_class(input: &str) -> Result<QueryAst> {
        let rest = input["ALTER CLASS".len()..].trim_start();
        let (class_name, rest) = Self::extract_quoted_or_word(rest);
        if class_name.is_empty() {
            return Err(CoreError::InvalidArgument(
                "missing class name in ALTER CLASS".to_string(),
            ));
        }
        let rest = rest.trim_start();
        if find_ignore_ascii_case(rest, "EXTENDS") == Some(0) {
            let after = safe_slice_from(rest, "EXTENDS".len()).trim_start();
            let (parent, _) = Self::extract_quoted_or_word(after);
            if parent.is_empty() {
                return Err(CoreError::InvalidArgument(
                    "missing parent class after EXTENDS".to_string(),
                ));
            }
            return Ok(QueryAst::AlterClassExtends {
                class_name,
                parent_name: parent,
            });
        }
        if find_ignore_ascii_case(rest, "DISJOINT WITH") == Some(0) {
            let after = safe_slice_from(rest, "DISJOINT WITH".len()).trim_start();
            let (other, _) = Self::extract_quoted_or_word(after);
            if other.is_empty() {
                return Err(CoreError::InvalidArgument(
                    "missing class after DISJOINT WITH".to_string(),
                ));
            }
            return Ok(QueryAst::AlterClassDisjoint {
                class_name,
                disjoint_with: other,
            });
        }
        if find_ignore_ascii_case(rest, "UNIQUE") == Some(0) {
            let after = safe_slice_from(rest, "UNIQUE".len()).trim_start();
            let inner = after
                .strip_prefix('(')
                .and_then(|s| s.split(')').next())
                .ok_or_else(|| {
                    CoreError::InvalidArgument(
                        "expected UNIQUE (col1, col2, ...) in ALTER CLASS".to_string(),
                    )
                })?;
            let columns: Vec<String> = inner
                .split(',')
                .map(|c| Self::strip_identifier_quotes(c.trim()).to_string())
                .filter(|c| !c.is_empty())
                .collect();
            if columns.is_empty() {
                return Err(CoreError::InvalidArgument(
                    "UNIQUE constraint must specify at least one column".to_string(),
                ));
            }
            return Ok(QueryAst::AlterClassUnique {
                class_name,
                columns,
            });
        }
        if find_ignore_ascii_case(rest, "RESTRICT") == Some(0) {
            let after = safe_slice_from(rest, "RESTRICT".len()).trim_start();
            let restriction = Self::parse_restriction(after)?;
            return Ok(QueryAst::AlterClassRestriction {
                class_name,
                restriction,
            });
        }
        Err(CoreError::InvalidArgument(
            "ALTER CLASS requires EXTENDS <parent>, DISJOINT WITH <class>, UNIQUE (cols), or RESTRICT <axiom>"
                .to_string(),
        ))
    }

    /// Parse one restriction axiom:
    ///   SOMEVALUESFROM <prop> <class> | ALLVALUESFROM <prop> <class>
    ///   | HASVALUE <prop> <literal> | MINCARDINALITY <prop> <n>
    ///   | MAXCARDINALITY <prop> <n> | EXACTCARDINALITY <prop> <n>
    fn parse_restriction(input: &str) -> Result<Restriction> {
        let input = input.trim_start();
        let (kw_len, parse_args): (usize, fn(&str) -> Result<Restriction>) =
            if find_ignore_ascii_case(input, "SOMEVALUESFROM") == Some(0) {
                ("SOMEVALUESFROM".len(), |rest| {
                    let (prop, rest) = Self::extract_quoted_or_word(rest);
                    let (class, _) = Self::extract_quoted_or_word(&rest);
                    if prop.is_empty() || class.is_empty() {
                        return Err(CoreError::InvalidArgument(
                            "SOMEVALUESFROM needs <property> <class>".to_string(),
                        ));
                    }
                    Ok(Restriction::SomeValuesFrom {
                        property: prop,
                        class,
                    })
                })
            } else if find_ignore_ascii_case(input, "ALLVALUESFROM") == Some(0) {
                ("ALLVALUESFROM".len(), |rest| {
                    let (prop, rest) = Self::extract_quoted_or_word(rest);
                    let (class, _) = Self::extract_quoted_or_word(&rest);
                    if prop.is_empty() || class.is_empty() {
                        return Err(CoreError::InvalidArgument(
                            "ALLVALUESFROM needs <property> <class>".to_string(),
                        ));
                    }
                    Ok(Restriction::AllValuesFrom {
                        property: prop,
                        class,
                    })
                })
            } else if find_ignore_ascii_case(input, "HASVALUE") == Some(0) {
                ("HASVALUE".len(), |rest| {
                    let (prop, rest) = Self::extract_quoted_or_word(rest);
                    let (val, _) = Self::extract_quoted_or_word(&rest);
                    if prop.is_empty() || val.is_empty() {
                        return Err(CoreError::InvalidArgument(
                            "HASVALUE needs <property> <literal>".to_string(),
                        ));
                    }
                    let literal = match Self::parse_literal(&val)? {
                        LiteralValue::String(s) => OntoLiteral::String(s),
                        LiteralValue::Int(i) => OntoLiteral::Int(i),
                        LiteralValue::Float(f) => OntoLiteral::Float(f),
                        LiteralValue::Bool(b) => OntoLiteral::Bool(b),
                        other => {
                            return Err(CoreError::InvalidArgument(format!(
                                "unsupported HASVALUE literal: {:?}",
                                other
                            )))
                        }
                    };
                    Ok(Restriction::HasValue {
                        property: prop,
                        value: literal,
                    })
                })
            } else if find_ignore_ascii_case(input, "MINCARDINALITY") == Some(0) {
                ("MINCARDINALITY".len(), |rest| {
                    let (prop, rest) = Self::extract_quoted_or_word(rest);
                    let (n, _) = Self::extract_quoted_or_word(&rest);
                    let min = n.parse::<usize>().map_err(|_| {
                        CoreError::InvalidArgument(
                            "MINCARDINALITY needs <property> <n>".to_string(),
                        )
                    })?;
                    Ok(Restriction::MinCardinality {
                        property: prop,
                        min,
                    })
                })
            } else if find_ignore_ascii_case(input, "MAXCARDINALITY") == Some(0) {
                ("MAXCARDINALITY".len(), |rest| {
                    let (prop, rest) = Self::extract_quoted_or_word(rest);
                    let (n, _) = Self::extract_quoted_or_word(&rest);
                    let max = n.parse::<usize>().map_err(|_| {
                        CoreError::InvalidArgument(
                            "MAXCARDINALITY needs <property> <n>".to_string(),
                        )
                    })?;
                    Ok(Restriction::MaxCardinality {
                        property: prop,
                        max,
                    })
                })
            } else if find_ignore_ascii_case(input, "EXACTCARDINALITY") == Some(0) {
                ("EXACTCARDINALITY".len(), |rest| {
                    let (prop, rest) = Self::extract_quoted_or_word(rest);
                    let (n, _) = Self::extract_quoted_or_word(&rest);
                    let count = n.parse::<usize>().map_err(|_| {
                        CoreError::InvalidArgument(
                            "EXACTCARDINALITY needs <property> <n>".to_string(),
                        )
                    })?;
                    Ok(Restriction::ExactCardinality {
                        property: prop,
                        count,
                    })
                })
            } else {
                return Err(CoreError::InvalidArgument(format!(
                    "unknown restriction axiom: {}",
                    input
                )));
            };
        parse_args(safe_slice_from(input, kw_len).trim_start())
    }

    /// Parse CREATE MATERIALIZED VIEW <name> AS <query>
    fn parse_create_materialized_view(input: &str) -> Result<QueryAst> {
        if !starts_with_ignore_ascii_case(input, "CREATE MATERIALIZED VIEW") {
            return Err(CoreError::InvalidArgument(
                "expected CREATE MATERIALIZED VIEW".to_string(),
            ));
        }

        let rest = input[24..].trim();
        let as_pos = find_ignore_ascii_case(rest, " AS ").ok_or_else(|| {
            CoreError::InvalidArgument("expected 'AS' in CREATE MATERIALIZED VIEW".to_string())
        })?;

        let name = safe_slice(rest, 0, as_pos).trim().to_string();
        let query_str = safe_slice_from(rest, as_pos + 4).trim();
        let query = Self::parse(query_str)?;

        Ok(QueryAst::CreateMaterializedView {
            name,
            query: Box::new(query),
        })
    }

    /// Parse DROP MATERIALIZED VIEW <name>
    /// Parse DROP ONTOLOGY <name>
    fn parse_drop_ontology(input: &str) -> Result<QueryAst> {
        if !starts_with_ignore_ascii_case(input, "DROP ONTOLOGY") {
            return Err(CoreError::InvalidArgument(
                "expected DROP ONTOLOGY".to_string(),
            ));
        }
        let (name, rest) = Self::split_word(input["DROP ONTOLOGY".len()..].trim())
            .ok_or_else(|| {
                CoreError::InvalidArgument("usage: DROP ONTOLOGY <name>".to_string())
            })?;
        if !rest.is_empty() {
            return Err(CoreError::InvalidArgument(format!(
                "trailing input in DROP ONTOLOGY: {rest}"
            )));
        }
        let name = name.trim_matches(|c| c == '"' || c == '\'' || c == '`');
        Ok(QueryAst::DropOntology {
            name: name.to_string(),
        })
    }

    fn parse_drop_materialized_view(input: &str) -> Result<QueryAst> {
        if !starts_with_ignore_ascii_case(input, "DROP MATERIALIZED VIEW") {
            return Err(CoreError::InvalidArgument(
                "expected DROP MATERIALIZED VIEW".to_string(),
            ));
        }

        let name = input[22..].trim().to_string();
        Ok(QueryAst::DropMaterializedView { name })
    }

    /// Parse REFRESH MATERIALIZED VIEW <name>
    fn parse_refresh_materialized_view(input: &str) -> Result<QueryAst> {
        if !starts_with_ignore_ascii_case(input, "REFRESH MATERIALIZED VIEW") {
            return Err(CoreError::InvalidArgument(
                "expected REFRESH MATERIALIZED VIEW".to_string(),
            ));
        }

        let name = input[25..].trim().to_string();
        Ok(QueryAst::RefreshMaterializedView { name })
    }

    /// Parses a CASE WHEN ... THEN ... ELSE ... END expression.
    fn parse_case_when(input: &str) -> Result<ValueExpr> {
        if !starts_with_ignore_ascii_case(input, "CASE ")
            && !starts_with_ignore_ascii_case(input, "CASE\n")
        {
            return Err(CoreError::InvalidArgument("expected CASE".to_string()));
        }

        let mut remaining = input[5..].trim();
        let mut when_branches = Vec::new();
        let mut else_expr: Option<Box<ValueExpr>> = None;

        loop {
            let remaining_trimmed = remaining.trim();

            if starts_with_ignore_ascii_case(remaining_trimmed, "WHEN ")
                || starts_with_ignore_ascii_case(remaining_trimmed, "WHEN\n")
            {
                // Find THEN keyword
                let then_pos = find_unquoted_ignore_ascii_case(remaining_trimmed, " THEN ")
                    .ok_or_else(|| {
                        CoreError::InvalidArgument("expected THEN after WHEN".to_string())
                    })?;
                let cond_str = safe_slice(remaining_trimmed, 5, then_pos).trim();
                remaining = safe_slice_from(remaining_trimmed, then_pos + 6).trim();

                // Parse condition as filter expression
                let (cond, _) = Self::parse_where(cond_str)?;

                // Find the end of THEN value (next WHEN, ELSE, or END)
                let (value_str, rest) =
                    Self::consume_until_keywords(remaining, &["WHEN", "ELSE", "END"]);
                let value = Self::parse_value_expr(&value_str)?;
                remaining = rest;

                if let Some(cond_expr) = cond {
                    when_branches.push((cond_expr, value));
                }
            } else if starts_with_ignore_ascii_case(remaining_trimmed, "ELSE ")
                || starts_with_ignore_ascii_case(remaining_trimmed, "ELSE\n")
            {
                remaining = remaining_trimmed[5..].trim();
                let (value_str, rest) = Self::consume_until_keywords(remaining, &["END"]);
                else_expr = Some(Box::new(Self::parse_value_expr(&value_str)?));
                remaining = rest;
            } else if starts_with_ignore_ascii_case(remaining_trimmed, "END") {
                break;
            } else {
                return Err(CoreError::InvalidArgument(format!(
                    "unexpected token in CASE: {}",
                    remaining
                )));
            }
        }

        Ok(ValueExpr::CaseWhen {
            when_branches,
            else_expr,
        })
    }

    /// Parses a value expression: column reference, literal, CASE WHEN, arithmetic, function, or scalar subquery.
    fn parse_value_expr(input: &str) -> Result<ValueExpr> {
        let input = input.trim();

        // CASE WHEN
        if starts_with_ignore_ascii_case(input, "CASE ") {
            return Self::parse_case_when(input);
        }

        // Scalar subquery: (SELECT ...)
        if input.starts_with('(')
            && starts_with_ignore_ascii_case(input[1..].trim_start(), "SELECT")
        {
            let subquery = Self::parse_subquery(input)?;
            return Ok(ValueExpr::ScalarSubquery(Box::new(subquery)));
        }

        // Try arithmetic FIRST: `FUNC(a) + INTERVAL '1 h'` and `NOW() - INTERVAL`
        // must split on the operator, not let the function call swallow the tail.
        // Operators inside parentheses (the usual case for function args) are
        // ignored by find_top_level_arithmetic.
        if let Some((op, pos)) = Self::find_top_level_arithmetic(input) {
            let left = Self::parse_value_expr(safe_slice(input, 0, pos))?;
            let right = Self::parse_value_expr(safe_slice_from(input, pos + 1))?;
            return Ok(ValueExpr::Arithmetic {
                op,
                left: Box::new(left),
                right: Box::new(right),
            });
        }

        // Built-in function: FUNC(args...)
        let func_names = [
            "COALESCE",
            "NULLIF",
            "CONCAT",
            "SUBSTRING",
            "UPPER",
            "LOWER",
            "NOW",
            "LENGTH",
            "TRIM",
            "ABS",
            "ROUND",
            // Temporal (Phase 1): truncation / extraction / binning.
            "DATE_TRUNC",
            "DATE_PART",
            "EXTRACT",
            "DATE_BIN",
            "TIME_BUCKET",
            "DOWNSAMPLE",
            "TO_TIMESTAMP",
            "TO_CHAR",
            "TO_DATE",
            "DATE_ADD",
            "DATE_SUB",
            // Time-series (Phase 2): aggregation over column values.
            "TS_MEAN",
            "TS_STDDEV",
            "TS_MIN",
            "TS_MAX",
            "TS_COUNT",
            "TS_SUM",
            "TS_MEDIAN",
            "TS_PERCENTILE",
            "TS_ANOMALY_DETECT",
            "TS_DTW",
            // Time-series derived operators (Phase 3).
            "RATE",
            "INCREASE",
            "DERIVATIVE",
            "DELTA",
            "LAST_POINT",
            "LAST",
            "FIRST",
            // Rolling window aggregates (Phase 3).
            "ROLLING_MEAN",
            "ROLLING_SUM",
            "ROLLING_MIN",
            "ROLLING_MAX",
        ];
        for func_name in &func_names {
            if starts_with_ignore_ascii_case(input, func_name)
                && input.len() > func_name.len()
                && input.as_bytes()[func_name.len()] == b'('
            {
                // Find matching closing paren
                let open = func_name.len();
                let close = Self::find_matching_paren_simple(safe_slice_from(input, open))? + open;
                let args_str = safe_slice(input, open + 1, close);
                let args: Vec<ValueExpr> = if args_str.trim().is_empty() {
                    Vec::new()
                } else {
                    Self::split_quoted(args_str, ',')
                        .iter()
                        .map(|s| Self::parse_value_expr(s.trim()))
                        .collect::<Result<Vec<_>>>()?
                };
                return Ok(ValueExpr::Function {
                    name: func_name.to_string(),
                    args,
                });
            }
        }

        // INTERVAL '7 days' — duration literal (nanoseconds as Int).
        if starts_with_ignore_ascii_case(input, "INTERVAL ") {
            return Ok(ValueExpr::Literal(Self::parse_literal(input)?));
        }

        // Literal
        if let Ok(lit) = Self::parse_literal(input) {
            if input.starts_with('\'')
                || input.starts_with('"')
                || input.eq_ignore_ascii_case("NULL")
                || input.eq_ignore_ascii_case("TRUE")
                || input.eq_ignore_ascii_case("FALSE")
                || input.parse::<i64>().is_ok()
                || input.parse::<f64>().is_ok()
            {
                return Ok(ValueExpr::Literal(lit));
            }
        }

        // Default: column reference
        Ok(ValueExpr::Column(input.to_string()))
    }

    /// Finds the top-level arithmetic operator (+ or -) at depth 0, preferring the rightmost one.
    fn find_top_level_arithmetic(input: &str) -> Option<(ArithmeticOp, usize)> {
        let mut depth = 0i32;
        let mut in_quote: Option<char> = None;
        let mut last_op: Option<(ArithmeticOp, usize)> = None;

        for (i, c) in input.char_indices() {
            if let Some(q) = in_quote {
                if c == q {
                    in_quote = None;
                }
                continue;
            }
            match c {
                '\'' | '"' => {
                    in_quote = Some(c);
                }
                '(' => {
                    depth += 1;
                }
                ')' => {
                    depth -= 1;
                }
                '+' if depth == 0 => {
                    last_op = Some((ArithmeticOp::Add, i));
                }
                '-' if depth == 0 && i > 0 => {
                    last_op = Some((ArithmeticOp::Sub, i));
                }
                '*' if depth == 0 => {
                    if last_op.is_none() {
                        last_op = Some((ArithmeticOp::Mul, i));
                    }
                }
                '/' if depth == 0 && last_op.is_none() => {
                    last_op = Some((ArithmeticOp::Div, i));
                }
                _ => {}
            }
        }
        last_op
    }

    /// Parses ANALYZE <table>
    fn parse_analyze(input: &str) -> Result<QueryAst> {
        if !starts_with_ignore_ascii_case(input, "ANALYZE") {
            return Err(CoreError::InvalidArgument("expected ANALYZE".to_string()));
        }
        let table = input[7..].trim().to_string();
        if table.is_empty() {
            return Err(CoreError::InvalidArgument(
                "expected table name after ANALYZE".to_string(),
            ));
        }
        Ok(QueryAst::Analyze { table })
    }

    fn parse_literal(s: &str) -> Result<LiteralValue> {
        let s = s.trim();

        if s.eq_ignore_ascii_case("NULL") {
            return Ok(LiteralValue::Null);
        }
        // Empty string from quoted input (e.g. '') is a valid empty string, not NULL.
        // Bare empty input is also treated as empty string (caller validates if needed).
        if s.eq_ignore_ascii_case("TRUE") {
            return Ok(LiteralValue::Bool(true));
        }
        if s.eq_ignore_ascii_case("FALSE") {
            return Ok(LiteralValue::Bool(false));
        }

        // INTERVAL '7 days' / INTERVAL '1 hour' → duration in nanoseconds.
        // Stored as Int so timestamp±interval arithmetic rides the integer path.
        if starts_with_ignore_ascii_case(s, "INTERVAL ") {
            let rest = s[8..].trim();
            let inner = if rest.starts_with('\'') && rest.ends_with('\'') && rest.len() >= 2 {
                safe_slice(rest, 1, rest.len() - 1).replace("''", "'")
            } else {
                rest.to_string()
            };
            let dur = onto_core::time_series::Duration::parse(&inner).ok_or_else(|| {
                CoreError::InvalidArgument(format!("invalid INTERVAL literal: {s}"))
            })?;
            return Ok(LiteralValue::Int(dur.0));
        }

        // String literal (single quotes only - double quotes are identifiers in SQL)
        // SQL-92 escaping: '' inside a single-quoted string is a literal single quote.
        if s.starts_with('\'') && s.ends_with('\'') {
            let inner = safe_slice(s, 1, s.len() - 1);
            return Ok(LiteralValue::String(inner.replace("''", "'")));
        }

        // Array literal: [1.0, 2.0, 3.0]
        if s.starts_with('[') && s.ends_with(']') {
            let inner = safe_slice(s, 1, s.len() - 1).trim();
            if inner.is_empty() {
                return Ok(LiteralValue::Array(Vec::new()));
            }
            let elements: Vec<LiteralValue> = inner
                .split(',')
                .map(|elem| Self::parse_literal(elem.trim()))
                .collect::<Result<Vec<_>>>()?;
            return Ok(LiteralValue::Array(elements));
        }

        // Number
        if let Ok(i) = s.parse::<i64>() {
            return Ok(LiteralValue::Int(i));
        }
        if let Ok(f) = s.parse::<f64>() {
            return Ok(LiteralValue::Float(f));
        }

        // Unquoted string
        Ok(LiteralValue::String(s.to_string()))
    }

    fn parse_word(input: &str) -> Result<(String, String)> {
        let input = input.trim_start();
        if input.is_empty() {
            return Ok((String::new(), String::new()));
        }
        // Double-quoted identifier: "My Table"
        if input.starts_with('"') {
            if let Some(end) = input[1..].find('"') {
                let word = input[1..1 + end].to_string();
                let rest = safe_slice_from(input, 1 + end + 1).trim_start().to_string();
                return Ok((word, rest));
            }
        }
        // Bracket-quoted identifier: [My Table]
        if input.starts_with('[') {
            if let Some(end) = input[1..].find(']') {
                let word = input[1..1 + end].to_string();
                let rest = safe_slice_from(input, 1 + end + 1).trim_start().to_string();
                return Ok((word, rest));
            }
        }
        // Bare word
        let end = input
            .find(|c: char| c.is_whitespace() || c == ';' || c == ',')
            .unwrap_or(input.len());
        Ok((
            safe_slice(input, 0, end).to_string(),
            safe_slice_from(input, end).trim_start().to_string(),
        ))
    }

    // ── Graph Query Parsers ──────────────────────────────────────────

    /// Parse CREATE VERTEX TABLE <name> (id STRING, name STRING, ...)
    fn parse_create_vertex_table(input: &str) -> Result<QueryAst> {
        let rest = input[20..].trim(); // Skip "CREATE VERTEX TABLE"
        let (name, rest) = Self::parse_word(rest)?;
        let rest = rest.trim();

        // Parse column definitions in parentheses
        if !rest.starts_with('(') {
            return Err(CoreError::InvalidArgument(
                "expected '(' after table name".to_string(),
            ));
        }
        let end = rest
            .find(')')
            .ok_or_else(|| CoreError::InvalidArgument("missing ')'".to_string()))?;
        let cols_str = safe_slice(rest, 1, end).trim();

        let columns = Self::parse_column_defs(cols_str)?;

        Ok(QueryAst::CreateVertexTable { name, columns })
    }

    /// Parse CREATE EDGE TABLE <name> (FROM <from_table> TO <to_table>, ...)
    fn parse_create_edge_table(input: &str) -> Result<QueryAst> {
        let rest = input[18..].trim(); // Skip "CREATE EDGE TABLE"
        let (name, rest) = Self::parse_word(rest)?;
        let rest = rest.trim();

        if !rest.starts_with('(') {
            return Err(CoreError::InvalidArgument(
                "expected '(' after table name".to_string(),
            ));
        }
        let end = rest
            .find(')')
            .ok_or_else(|| CoreError::InvalidArgument("missing ')'".to_string()))?;
        let inner = safe_slice(rest, 1, end).trim();

        // Parse FROM and TO clauses
        let from_pos = find_ignore_ascii_case(inner, "FROM ")
            .ok_or_else(|| CoreError::InvalidArgument("expected FROM".to_string()))?;
        let to_pos = find_ignore_ascii_case(inner, " TO ")
            .ok_or_else(|| CoreError::InvalidArgument("expected TO".to_string()))?;

        let from_table = safe_slice(inner, from_pos + 5, to_pos).trim().to_string();
        let after_to = safe_slice_from(inner, to_pos + 4).trim();
        let (to_table, cols_str) = Self::parse_word(after_to)?;

        let columns = if cols_str.starts_with(',') {
            Self::parse_column_defs(cols_str[1..].trim())?
        } else {
            vec![]
        };

        Ok(QueryAst::CreateEdgeTable {
            name,
            from_table,
            to_table,
            columns,
        })
    }

    /// Parse INSERT VERTEX INTO <table> (id, labels, props...)
    fn parse_insert_vertex(input: &str) -> Result<QueryAst> {
        let rest = input[13..].trim(); // Skip "INSERT VERTEX"
        let rest = rest
            .strip_prefix("INTO")
            .ok_or_else(|| CoreError::InvalidArgument("expected INTO".to_string()))?
            .trim();
        let (table, rest) = Self::parse_word(rest)?;

        // For simplicity, parse as a structured format
        // INSERT VERTEX INTO Person SET id = 'alice', labels = ['Person'], name = 'Alice'
        if starts_with_ignore_ascii_case(&rest, "SET") {
            let props_str = rest[3..].trim();
            let props = Self::parse_set_assignments(props_str)?;

            // Extract id from properties
            let id = props
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("id"))
                .and_then(|(_, v)| match v {
                    LiteralValue::String(s) => Some(s.clone()),
                    _ => None,
                })
                .unwrap_or_default();

            Ok(QueryAst::InsertVertex {
                table,
                id,
                labels: vec![],
                properties: props,
            })
        } else {
            Err(CoreError::InvalidArgument(
                "expected SET after table name".to_string(),
            ))
        }
    }

    /// Parse INSERT EDGE INTO <table> SET ...
    fn parse_insert_edge(input: &str) -> Result<QueryAst> {
        let rest = input[12..].trim(); // Skip "INSERT EDGE"
        let rest = rest
            .strip_prefix("INTO")
            .ok_or_else(|| CoreError::InvalidArgument("expected INTO".to_string()))?
            .trim();
        let (table, rest) = Self::parse_word(rest)?;

        if starts_with_ignore_ascii_case(&rest, "SET") {
            let props_str = rest[3..].trim();
            let props = Self::parse_set_assignments(props_str)?;

            // Extract required fields
            let get_str = |key: &str| -> String {
                props
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(key))
                    .and_then(|(_, v)| match v {
                        LiteralValue::String(s) => Some(s.clone()),
                        _ => None,
                    })
                    .unwrap_or_default()
            };

            Ok(QueryAst::InsertEdge {
                table,
                id: get_str("id"),
                from_id: get_str("from"),
                to_id: get_str("to"),
                label: get_str("label"),
                properties: props,
            })
        } else {
            Err(CoreError::InvalidArgument(
                "expected SET after table name".to_string(),
            ))
        }
    }

    /// Parse GRAPH TRAVERSE FROM <id> [IN|OUT|BOTH] [LABEL <label>] [DEPTH <n>]
    fn parse_graph_traverse(input: &str) -> Result<QueryAst> {
        let rest = input[15..].trim(); // Skip "GRAPH TRAVERSE"
        let rest = rest
            .strip_prefix("FROM")
            .ok_or_else(|| CoreError::InvalidArgument("expected FROM".to_string()))?
            .trim();

        let (start_id, rest) = Self::parse_word(rest)?;
        let mut remaining = rest.trim().to_string();

        // Parse direction
        let mut direction = GraphDirection::Out;
        if starts_with_ignore_ascii_case(&remaining, "IN")
            && !starts_with_ignore_ascii_case(&remaining, "INTO")
        {
            direction = GraphDirection::In;
            remaining = remaining[2..].trim().to_string();
        } else if starts_with_ignore_ascii_case(&remaining, "OUT") {
            direction = GraphDirection::Out;
            remaining = remaining[3..].trim().to_string();
        } else if starts_with_ignore_ascii_case(&remaining, "BOTH") {
            direction = GraphDirection::Both;
            remaining = remaining[4..].trim().to_string();
        }

        // Parse LABEL
        let mut edge_label = None;
        if starts_with_ignore_ascii_case(&remaining, "LABEL") {
            remaining = remaining[5..].trim().to_string();
            let (label, r) = Self::parse_word(&remaining)?;
            edge_label = Some(label);
            remaining = r.trim().to_string();
        }

        // Parse DEPTH
        let mut max_depth = 3; // Default
        if starts_with_ignore_ascii_case(&remaining, "DEPTH") {
            remaining = remaining[5..].trim().to_string();
            let (depth_str, r) = Self::parse_word(&remaining)?;
            max_depth = depth_str.parse().unwrap_or(3);
            remaining = r.trim().to_string();
        }

        // Parse optional WHERE
        let filter = if starts_with_ignore_ascii_case(&remaining, "WHERE") {
            let (f, _) = Self::parse_where(&remaining[5..])?;
            f
        } else {
            None
        };

        Ok(QueryAst::GraphTraverse {
            start_id,
            direction,
            edge_label,
            max_depth,
            filter,
        })
    }

    /// Parse GRAPH MATCH pattern
    ///
    /// Syntax: GRAPH MATCH (a:Label) -[e:edge_label]-> (b:Label) [WHERE ...] RETURN ...
    ///
    /// Supports:
    /// - Single-hop: `(a:Person) -[e:KNOWS]-> (b:Person)`
    /// - Multi-hop: `(a:Person) -[e1:KNOWS]-> (b:Person) -[e2:WORKS_AT]-> (c:Company)`
    /// - Incoming: `(a:Person) <-[e:MANAGES]- (b:Manager)`
    /// - Both directions: `(a:Person) -[e:FRIEND]- (b:Person)`
    fn parse_graph_match(input: &str) -> Result<QueryAst> {
        let rest = input[11..].trim(); // Skip "GRAPH MATCH"

        // Split at RETURN (if present) to separate pattern from return clause
        let (pattern_str, returns_str) =
            if let Some(ret_pos) = find_ignore_ascii_case(rest, " RETURN ") {
                (
                    safe_slice(rest, 0, ret_pos).trim(),
                    safe_slice_from(rest, ret_pos + 8).trim(),
                )
            } else if let Some(ret_pos) = find_ignore_ascii_case(rest, "RETURN") {
                let after = safe_slice_from(rest, ret_pos + 6).trim();
                (safe_slice(rest, 0, ret_pos).trim(), after)
            } else {
                (rest, "")
            };

        // Split at WHERE to separate pattern from filter
        let (pattern_part, filter_str) =
            if let Some(wh_pos) = find_unquoted_ignore_ascii_case(pattern_str, " WHERE ") {
                (
                    safe_slice(pattern_str, 0, wh_pos).trim(),
                    Some(safe_slice_from(pattern_str, wh_pos + 7).trim()),
                )
            } else {
                (pattern_str, None)
            };

        // Parse the pattern: sequence of nodes and edges
        // Pattern format: (var:Label) -[var:label]-> (var:Label) <-[var:label]- (var:Label)
        let mut nodes = Vec::new();
        let mut edges = Vec::new();
        let mut remaining = pattern_part.trim();

        // Parse first node
        let (first_node, after_first_node) = Self::parse_graph_node(remaining)?;
        nodes.push(first_node);
        remaining = after_first_node.trim();

        // Parse alternating edges and nodes
        while !remaining.is_empty() {
            // Try to parse an edge: -[var:label]-> or <-[var:label]-
            let (edge, after_edge) = match Self::parse_graph_edge(remaining) {
                Ok(r) => r,
                Err(_) => break,
            };

            let from_node = nodes.last().unwrap().variable.clone();

            // Parse the next node
            let (next_node, after_next_node) = Self::parse_graph_node(after_edge.trim())?;
            let to_node = next_node.variable.clone();

            // Update edge with correct from/to based on direction
            let mut edge = edge;
            match edge.direction {
                GraphDirection::Out => {
                    edge.from = from_node;
                    edge.to = to_node;
                }
                GraphDirection::In => {
                    edge.from = to_node;
                    edge.to = from_node;
                }
                GraphDirection::Both => {
                    edge.from = from_node;
                    edge.to = to_node;
                }
            }

            edges.push(edge);
            nodes.push(next_node);
            remaining = after_next_node.trim();
        }

        // Parse optional WHERE
        let filter = if let Some(fstr) = filter_str {
            Self::parse_where(fstr)?.0
        } else {
            None
        };

        // Parse RETURN columns
        let returns: Vec<String> = if !returns_str.is_empty() {
            returns_str
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        } else {
            vec![]
        };

        Ok(QueryAst::GraphMatch {
            pattern: GraphPattern { nodes, edges },
            filter,
            returns,
        })
    }

    /// Parse a graph node pattern: (variable:Label) or (variable) or (:Label)
    fn parse_graph_node(input: &str) -> Result<(GraphNode, &str)> {
        let input = input.trim();
        if !input.starts_with('(') {
            return Err(CoreError::InvalidArgument(format!(
                "expected '(' for graph node, got: {}",
                &input[..input.len().min(20)]
            )));
        }

        let close = input
            .find(')')
            .ok_or_else(|| CoreError::InvalidArgument("unmatched '(' in graph node".to_string()))?;

        let inner = safe_slice(input, 1, close).trim();
        let remaining = safe_slice_from(input, close + 1);

        // Parse variable:Label or variable or :Label
        let (variable, label) = if inner.is_empty() {
            (String::new(), None)
        } else if let Some(colon_pos) = inner.find(':') {
            let var = safe_slice(inner, 0, colon_pos).trim().to_string();
            let lbl = safe_slice_from(inner, colon_pos + 1).trim().to_string();
            let lbl = if lbl.is_empty() { None } else { Some(lbl) };
            (var, lbl)
        } else {
            // Just a variable name, no label
            (inner.trim().to_string(), None)
        };

        Ok((GraphNode { variable, label }, remaining))
    }

    /// Parse a graph edge pattern: -[var:label]-> or <-[var:label]- or -[var:label]-
    fn parse_graph_edge(input: &str) -> Result<(GraphEdge, &str)> {
        let input = input.trim();

        // Detect direction by checking arrow pattern
        // Pattern 1: -[...]->  (outgoing)
        // Pattern 2: <-[...]-  (incoming)
        // Pattern 3: -[...]-   (both)

        if input.starts_with('<') && input.starts_with("<-") {
            // Incoming: <-[var:label]-
            let after_arrow = &input[2..]; // skip <-
            if !after_arrow.starts_with('[') {
                return Err(CoreError::InvalidArgument(
                    "expected '[' after '<-'".to_string(),
                ));
            }
            let close_bracket = after_arrow.find(']').ok_or_else(|| {
                CoreError::InvalidArgument("unmatched '[' in graph edge".to_string())
            })?;
            let inner = safe_slice(after_arrow, 1, close_bracket).trim();
            let after_bracket = safe_slice_from(after_arrow, close_bracket + 1).trim();

            // Expect '-' after ']'
            if !after_bracket.starts_with('-') {
                return Err(CoreError::InvalidArgument(
                    "expected '-' after ']' in incoming edge".to_string(),
                ));
            }
            let remaining = safe_slice_from(after_bracket, 1);

            let (var, label) = Self::parse_edge_inner(inner)?;
            Ok((
                GraphEdge {
                    variable: var,
                    label,
                    from: String::new(), // filled by caller
                    to: String::new(),   // filled by caller
                    direction: GraphDirection::In,
                },
                remaining,
            ))
        } else if input.starts_with('-') {
            // Check if outgoing: -[...]-> or both: -[...]-
            let after_dash = &input[1..]; // skip first -
            if !after_dash.starts_with('[') {
                return Err(CoreError::InvalidArgument(
                    "expected '[' after '-'".to_string(),
                ));
            }
            let close_bracket = after_dash.find(']').ok_or_else(|| {
                CoreError::InvalidArgument("unmatched '[' in graph edge".to_string())
            })?;
            let inner = safe_slice(after_dash, 1, close_bracket).trim();
            let after_bracket = safe_slice_from(after_dash, close_bracket + 1).trim();

            // Check for -> (outgoing) or - (both)
            if after_bracket.starts_with("->") {
                let remaining = safe_slice_from(after_bracket, 2);
                let (var, label) = Self::parse_edge_inner(inner)?;
                Ok((
                    GraphEdge {
                        variable: var,
                        label,
                        from: String::new(),
                        to: String::new(),
                        direction: GraphDirection::Out,
                    },
                    remaining,
                ))
            } else if after_bracket.starts_with('-') {
                let remaining = safe_slice_from(after_bracket, 1);
                let (var, label) = Self::parse_edge_inner(inner)?;
                Ok((
                    GraphEdge {
                        variable: var,
                        label,
                        from: String::new(),
                        to: String::new(),
                        direction: GraphDirection::Both,
                    },
                    remaining,
                ))
            } else {
                Err(CoreError::InvalidArgument(format!(
                    "expected '->' or '-' after ']' in graph edge, got: {}",
                    &after_bracket[..after_bracket.len().min(20)]
                )))
            }
        } else {
            Err(CoreError::InvalidArgument(format!(
                "expected '-' or '<-' for graph edge, got: {}",
                &input[..input.len().min(20)]
            )))
        }
    }

    /// Parse edge inner content: var:label or var or :label
    fn parse_edge_inner(inner: &str) -> Result<(Option<String>, Option<String>)> {
        let inner = inner.trim();
        if inner.is_empty() {
            return Ok((None, None));
        }

        if let Some(colon_pos) = inner.find(':') {
            let var = safe_slice(inner, 0, colon_pos).trim().to_string();
            let label = safe_slice_from(inner, colon_pos + 1).trim().to_string();
            let var = if var.is_empty() { None } else { Some(var) };
            let label = if label.is_empty() { None } else { Some(label) };
            Ok((var, label))
        } else {
            // Bare identifier: the relationship LABEL (Cypher-style shorthand
            // `-[KNOWS]->`). It used to be taken as a bare variable with no
            // label, which made the edge unmatchable — GRAPH MATCH silently
            // returned empty rows for `-[triggers]->`-style patterns.
            let inner = inner.trim();
            if inner.is_empty() {
                Ok((None, None))
            } else {
                Ok((None, Some(inner.to_string())))
            }
        }
    }

    /// Parse GRAPH SHORTEST PATH FROM <id1> TO <id2> [MAX DEPTH <n>]
    fn parse_graph_shortest_path(input: &str) -> Result<QueryAst> {
        let rest = input[20..].trim(); // Skip "GRAPH SHORTEST PATH"
        let rest = rest
            .strip_prefix("FROM")
            .ok_or_else(|| CoreError::InvalidArgument("expected FROM".to_string()))?
            .trim();

        let (from_id, rest) = Self::parse_word(rest)?;
        let rest = rest.trim();
        let rest = rest
            .strip_prefix("TO")
            .ok_or_else(|| CoreError::InvalidArgument("expected TO".to_string()))?
            .trim();

        let (to_id, rest) = Self::parse_word(rest)?;
        let mut rest = rest.trim();

        // Parse MAX DEPTH
        let mut max_depth = 10; // Default
        if starts_with_ignore_ascii_case(rest, "MAX") {
            rest = rest[3..].trim();
            if starts_with_ignore_ascii_case(rest, "DEPTH") {
                rest = rest[5..].trim();
                let (depth_str, _) = Self::parse_word(rest)?;
                max_depth = depth_str.parse().unwrap_or(10);
            }
        }

        Ok(QueryAst::GraphShortestPath {
            from_id,
            to_id,
            max_depth,
        })
    }

    /// Parses GRAPH ANALYZE <algorithm> FROM <relation_type> [PARAMS ...]
    ///
    /// Supported algorithms:
    /// - pagerank [DAMPING <f>] [ITERATIONS <n>] [TOLERANCE <f>]
    /// - connected_components
    /// - betweenness_centrality
    /// - degree_distribution
    /// - clustering_coefficient
    /// - subgraph_extraction [LABELS <l1>,<l2>,...]
    fn parse_graph_analyze(input: &str) -> Result<QueryAst> {
        let mut remaining = input[14..].trim().to_string(); // Skip "GRAPH ANALYZE"

        // Parse algorithm name
        let (algorithm, rest) = Self::parse_word(&remaining)?;
        remaining = rest.trim().to_string();

        // Parse FROM <relation_type>
        remaining = remaining
            .strip_prefix("FROM")
            .ok_or_else(|| CoreError::InvalidArgument("expected FROM <relation_type>".to_string()))?
            .trim()
            .to_string();

        let (relation_type, rest) = Self::parse_word(&remaining)?;
        remaining = rest.trim().to_string();

        // Parse optional parameters
        let mut params = GraphAnalyzeParams::default();

        while !remaining.is_empty() {
            if starts_with_ignore_ascii_case(&remaining, "DAMPING") {
                remaining = remaining[7..].trim().to_string();
                let (val_str, rest) = Self::parse_word(&remaining)?;
                params.damping_factor = val_str.parse().ok();
                remaining = rest.trim().to_string();
            } else if starts_with_ignore_ascii_case(&remaining, "ITERATIONS") {
                remaining = remaining[10..].trim().to_string();
                let (val_str, rest) = Self::parse_word(&remaining)?;
                params.max_iterations = val_str.parse().ok();
                remaining = rest.trim().to_string();
            } else if starts_with_ignore_ascii_case(&remaining, "TOLERANCE") {
                remaining = remaining[9..].trim().to_string();
                let (val_str, rest) = Self::parse_word(&remaining)?;
                params.tolerance = val_str.parse().ok();
                remaining = rest.trim().to_string();
            } else if starts_with_ignore_ascii_case(&remaining, "DEPTH") {
                remaining = remaining[5..].trim().to_string();
                let (val_str, rest) = Self::parse_word(&remaining)?;
                params.max_depth = val_str.parse().ok();
                remaining = rest.trim().to_string();
            } else if starts_with_ignore_ascii_case(&remaining, "LABELS") {
                remaining = remaining[6..].trim().to_string();
                // Parse comma-separated labels until end of input or next keyword
                let labels_str: String = remaining
                    .split_whitespace()
                    .take_while(|w| {
                        !w.eq_ignore_ascii_case("DAMPING")
                            && !w.eq_ignore_ascii_case("ITERATIONS")
                            && !w.eq_ignore_ascii_case("TOLERANCE")
                            && !w.eq_ignore_ascii_case("DEPTH")
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                let labels: Vec<String> = labels_str
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                // Advance remaining past the labels
                let consumed = labels_str.len();
                remaining = remaining[consumed..].trim().to_string();
                params.vertex_labels = Some(labels);
            } else {
                break;
            }
        }

        Ok(QueryAst::GraphAnalyze {
            algorithm,
            relation_type,
            params,
        })
    }

    /// Parses SYSTEM ACTIVATE '<class>::<pk>' '<reason>'
    fn parse_system_activate(input: &str) -> Result<QueryAst> {
        let rest = input[15..].trim(); // Skip "SYSTEM ACTIVATE"
        let entity = Self::extract_quoted_path(rest)?;
        let after_entity = &rest[rest.find(['\'', '"']).unwrap_or(0)..];
        let after_entity = &after_entity[1..]; // skip opening quote
        let quote_char = rest.as_bytes()[rest.find(['\'', '"']).unwrap_or(0)] as char;
        let end = after_entity.find(quote_char).unwrap_or(after_entity.len());
        let after_entity = safe_slice_from(after_entity, end + 1).trim();
        let reason = if !after_entity.is_empty() {
            Self::extract_quoted_path(after_entity)?
        } else {
            "manual".to_string()
        };
        Ok(QueryAst::SystemActivate { entity, reason })
    }

    /// Parses BACKUP TO '<path>'
    fn parse_backup(input: &str) -> Result<QueryAst> {
        let rest = input[6..].trim(); // Skip "BACKUP"
        let rest = rest
            .strip_prefix("TO")
            .ok_or_else(|| CoreError::InvalidArgument("expected BACKUP TO '<path>'".to_string()))?
            .trim();
        let path = Self::extract_quoted_path(rest)?;
        Ok(QueryAst::Backup { path })
    }

    /// Parses RESTORE FROM '<path>'
    fn parse_restore(input: &str) -> Result<QueryAst> {
        let rest = input[7..].trim(); // Skip "RESTORE"
        let rest = rest
            .strip_prefix("FROM")
            .ok_or_else(|| {
                CoreError::InvalidArgument("expected RESTORE FROM '<path>'".to_string())
            })?
            .trim();
        let path = Self::extract_quoted_path(rest)?;
        Ok(QueryAst::Restore { path })
    }

    /// Extracts a quoted path string from the input (supports single and double quotes).
    fn extract_quoted_path(input: &str) -> Result<String> {
        let trimmed = input.trim();
        let quote_pos = trimmed
            .find('\'')
            .or_else(|| trimmed.find('"'))
            .ok_or_else(|| CoreError::InvalidArgument("expected quoted path".to_string()))?;
        let quote_char = trimmed.as_bytes()[quote_pos] as char;
        let end = safe_slice_from(trimmed, quote_pos + 1)
            .find(quote_char)
            .ok_or_else(|| CoreError::InvalidArgument("unterminated path string".to_string()))?;
        Ok(safe_slice(trimmed, quote_pos + 1, quote_pos + 1 + end).to_string())
    }

    /// Parse column definitions: "name STRING, age INT, ..."
    fn parse_column_defs(input: &str) -> Result<Vec<ColumnDef>> {
        let mut columns = Vec::new();
        for part in input.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let tokens: Vec<&str> = part.split_whitespace().collect();
            if tokens.len() >= 2 {
                columns.push(ColumnDef {
                    name: tokens[0].to_string(),
                    col_type: tokens[1].to_string(),
                    required: tokens.len() > 2 && tokens[2].eq_ignore_ascii_case("REQUIRED"),
                });
            }
        }
        Ok(columns)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_show_classes() {
        for sql in ["SHOW CLASSES", "SHOW TABLES", "show classes"] {
            let ast = QueryParser::parse(sql).unwrap();
            assert!(matches!(ast, QueryAst::ShowClasses), "sql: {}", sql);
            assert!(ast.is_read_only(), "sql: {}", sql);
        }
    }

    #[test]
    fn test_parse_show_schemas() {
        let ast = QueryParser::parse("SHOW SCHEMAS").unwrap();
        assert!(matches!(ast, QueryAst::ShowSchemas));
        assert!(ast.is_read_only());
    }

    #[test]
    fn test_parse_drop_ontology() {
        let ast = QueryParser::parse("DROP ONTOLOGY edge_ai").unwrap();
        match &ast {
            QueryAst::DropOntology { name } => assert_eq!(name, "edge_ai"),
            _ => panic!("expected DropOntology"),
        }
        assert!(!ast.is_read_only());

        // 引号包裹的名称
        for sql in [
            "DROP ONTOLOGY \"tp8901_risk\"",
            "drop ontology tp8901_risk",
        ] {
            let ast = QueryParser::parse(sql).unwrap();
            match ast {
                QueryAst::DropOntology { name } => assert_eq!(name, "tp8901_risk"),
                _ => panic!("expected DropOntology for {sql}"),
            }
        }

        // 缺名称 / 多余输入
        assert!(QueryParser::parse("DROP ONTOLOGY").is_err());
        assert!(QueryParser::parse("DROP ONTOLOGY a b").is_err());
    }

    #[test]
    fn test_parse_describe() {
        let ast = QueryParser::parse("DESCRIBE sembio.Variant").unwrap();
        match ast {
            QueryAst::Describe { class } => assert_eq!(class, "sembio.Variant"),
            _ => panic!("expected Describe"),
        }
        assert!(QueryParser::parse("DESCRIBE sembio.Variant")
            .unwrap()
            .is_read_only());

        let ast = QueryParser::parse("SHOW COLUMNS FROM sembio.Gene").unwrap();
        match ast {
            QueryAst::Describe { class } => assert_eq!(class, "sembio.Gene"),
            _ => panic!("expected Describe from SHOW COLUMNS"),
        }

        let ast = QueryParser::parse("DESC sembio.Disease").unwrap();
        match ast {
            QueryAst::Describe { class } => assert_eq!(class, "sembio.Disease"),
            _ => panic!("expected Describe from DESC"),
        }
    }

    #[test]
    fn test_parse_show_table_stats_still_works() {
        let ast = QueryParser::parse("SHOW TABLE STATS sembio.Variant").unwrap();
        match ast {
            QueryAst::ShowTableStats { class } => assert_eq!(class, "sembio.Variant"),
            _ => panic!("expected ShowTableStats"),
        }
    }

    #[test]
    fn test_parse_insert() {
        let ast =
            QueryParser::parse("INSERT INTO Product (name, price) VALUES ('iPhone', 999)").unwrap();
        match ast {
            QueryAst::Insert {
                class,
                columns,
                values,
            } => {
                assert_eq!(class, "Product");
                assert_eq!(columns, vec!["name", "price"]);
                assert_eq!(values.len(), 2);
            }
            _ => panic!("expected Insert"),
        }
    }

    #[test]
    fn test_parse_select() {
        let ast = QueryParser::parse("SELECT name, price FROM Product WHERE price > 100 LIMIT 10")
            .unwrap();
        match ast {
            QueryAst::Select { from, limit, .. } => {
                assert_eq!(from, "Product");
                assert_eq!(limit, Some(10));
            }
            _ => panic!("expected Select"),
        }
    }

    #[test]
    fn test_parse_match() {
        let ast =
            QueryParser::parse("MATCH (p: Product) WHERE price > 100 RETURN name, price").unwrap();
        match ast {
            QueryAst::Match {
                variable, class, ..
            } => {
                assert_eq!(variable, "p");
                assert_eq!(class, "Product");
            }
            _ => panic!("expected Match"),
        }
    }

    #[test]
    fn test_parse_create_ontology() {
        let ast = QueryParser::parse("CREATE ONTOLOGY shop (CLASS Product)").unwrap();
        match ast {
            QueryAst::CreateOntology { sql } => {
                assert!(sql.contains("CREATE ONTOLOGY"));
            }
            _ => panic!("expected CreateOntology"),
        }
    }

    #[test]
    fn test_parse_backup() {
        let ast = QueryParser::parse("BACKUP TO '/tmp/backup'").unwrap();
        match ast {
            QueryAst::Backup { path } => assert_eq!(path, "/tmp/backup"),
            _ => panic!("expected Backup"),
        }
    }

    #[test]
    fn test_parse_backup_double_quotes() {
        let ast = QueryParser::parse("BACKUP TO \"/data/backup\"").unwrap();
        match ast {
            QueryAst::Backup { path } => assert_eq!(path, "/data/backup"),
            _ => panic!("expected Backup"),
        }
    }

    #[test]
    fn test_parse_backup_missing_path() {
        assert!(QueryParser::parse("BACKUP TO").is_err());
    }

    #[test]
    fn test_parse_restore() {
        let ast = QueryParser::parse("RESTORE FROM '/tmp/backup'").unwrap();
        match ast {
            QueryAst::Restore { path } => assert_eq!(path, "/tmp/backup"),
            _ => panic!("expected Restore"),
        }
    }

    #[test]
    fn test_parse_restore_missing_from() {
        assert!(QueryParser::parse("RESTORE '/tmp/backup'").is_err());
    }

    #[test]
    fn test_parse_flush() {
        let ast = QueryParser::parse("FLUSH").unwrap();
        assert!(matches!(ast, QueryAst::Flush));
    }

    #[test]
    fn test_parse_create_ontology_property() {
        let ast = QueryParser::parse(
            "CREATE DATATYPE PROPERTY \"mw_freebase\" DOMAIN \"sembio.CompoundProperty\" RANGE \"FLOAT64\" REQUIRED",
        )
        .unwrap();
        match ast {
            QueryAst::CreateOntologyProperty {
                name,
                domain,
                range,
                required,
                multi_valued,
                ..
            } => {
                assert_eq!(name, "mw_freebase");
                assert_eq!(domain, "sembio.CompoundProperty");
                assert_eq!(range, "FLOAT64");
                assert!(required);
                assert!(!multi_valued);
            }
            other => panic!("expected CreateOntologyProperty, got {:?}", other),
        }
    }

    #[test]
    fn test_parse_alter_ontology_property() {
        let ast = QueryParser::parse(
            "ALTER PROPERTY mw_freebase DOMAIN sembio.CompoundProperty RANGE FLOAT64",
        )
        .unwrap();
        match ast {
            QueryAst::AlterOntologyProperty {
                name,
                domain,
                range,
                required,
                inverse_of,
                is_functional,
                is_symmetric,
                is_transitive,
            } => {
                assert_eq!(name, "mw_freebase");
                assert_eq!(domain, "sembio.CompoundProperty");
                assert_eq!(range.as_deref(), Some("FLOAT64"));
                assert!(!required);
                assert!(inverse_of.is_none());
                assert!(!is_functional && !is_symmetric && !is_transitive);
            }
            other => panic!("expected AlterOntologyProperty, got {:?}", other),
        }

        // Missing DOMAIN and a total absence of changes must error
        assert!(QueryParser::parse("ALTER PROPERTY p DOMAIN C").is_err());
        assert!(QueryParser::parse("ALTER PROPERTY p RANGE FLOAT64").is_err());
        assert!(QueryParser::parse("ALTER PROPERTY").is_err());
    }

    #[test]
    fn test_parse_alter_ontology_property_characteristics() {
        // Characteristics only, with the optional CHARACTERISTICS marker.
        let ast = QueryParser::parse(
            "ALTER PROPERTY interacts_with DOMAIN Protein CHARACTERISTICS SYMMETRIC",
        )
        .unwrap();
        match ast {
            QueryAst::AlterOntologyProperty {
                name,
                domain,
                range,
                is_symmetric,
                is_functional,
                is_transitive,
                ..
            } => {
                assert_eq!(name, "interacts_with");
                assert_eq!(domain, "Protein");
                assert!(range.is_none(), "range must stay untouched");
                assert!(is_symmetric);
                assert!(!is_functional && !is_transitive);
            }
            other => panic!("expected AlterOntologyProperty, got {:?}", other),
        }

        // Bare keywords without the marker + INVERSE OF.
        let ast = QueryParser::parse(
            "ALTER PROPERTY catalyzed_by DOMAIN Protein INVERSE OF catalyzes TRANSITIVE FUNCTIONAL",
        )
        .unwrap();
        match ast {
            QueryAst::AlterOntologyProperty {
                inverse_of,
                is_functional,
                is_transitive,
                is_symmetric,
                required,
                ..
            } => {
                assert_eq!(inverse_of.as_deref(), Some("catalyzes"));
                assert!(is_functional && is_transitive);
                assert!(!is_symmetric && !required);
            }
            other => panic!("expected AlterOntologyProperty, got {:?}", other),
        }

        // REQUIRED-only change is valid.
        let ast = QueryParser::parse("ALTER PROPERTY name DOMAIN Drug REQUIRED").unwrap();
        match ast {
            QueryAst::AlterOntologyProperty {
                required, range, ..
            } => {
                assert!(required);
                assert!(range.is_none());
            }
            other => panic!("expected AlterOntologyProperty, got {:?}", other),
        }
    }

    #[test]
    fn test_parse_alter_class_axioms() {
        let ast = QueryParser::parse("ALTER CLASS Drug DISJOINT WITH Disease").unwrap();
        match ast {
            QueryAst::AlterClassDisjoint {
                class_name,
                disjoint_with,
            } => {
                assert_eq!(class_name, "Drug");
                assert_eq!(disjoint_with, "Disease");
            }
            other => panic!("expected AlterClassDisjoint, got {:?}", other),
        }

        let ast = QueryParser::parse("ALTER CLASS Drug UNIQUE (drug_id, atc_code)").unwrap();
        match ast {
            QueryAst::AlterClassUnique {
                class_name,
                columns,
            } => {
                assert_eq!(class_name, "Drug");
                assert_eq!(columns, vec!["drug_id".to_string(), "atc_code".to_string()]);
            }
            other => panic!("expected AlterClassUnique, got {:?}", other),
        }

        let ast = QueryParser::parse("ALTER CLASS Protein RESTRICT MINCARDINALITY has_structure 1")
            .unwrap();
        match ast {
            QueryAst::AlterClassRestriction {
                class_name,
                restriction,
            } => {
                assert_eq!(class_name, "Protein");
                assert_eq!(
                    restriction,
                    Restriction::MinCardinality {
                        property: "has_structure".into(),
                        min: 1
                    }
                );
            }
            other => panic!("expected AlterClassRestriction, got {:?}", other),
        }

        let ast =
            QueryParser::parse("ALTER CLASS Drug RESTRICT SOMEVALUESFROM treats Disease").unwrap();
        match ast {
            QueryAst::AlterClassRestriction { restriction, .. } => {
                assert_eq!(
                    restriction,
                    Restriction::SomeValuesFrom {
                        property: "treats".into(),
                        class: "Disease".into()
                    }
                );
            }
            other => panic!("expected AlterClassRestriction, got {:?}", other),
        }

        assert!(QueryParser::parse("ALTER CLASS X RESTRICT BOGUS a b").is_err());
        assert!(QueryParser::parse("ALTER CLASS X").is_err());
        assert!(QueryParser::parse("ALTER CLASS X UNIQUE ()").is_err());
    }

    // ===== AND/OR Precedence Tests =====

    fn extract_filter(ast: &QueryAst) -> &Option<FilterExpr> {
        match ast {
            QueryAst::Select { filter, .. } => filter,
            _ => panic!("expected Select"),
        }
    }

    #[test]
    fn test_and_binds_tighter_than_or() {
        // a=1 OR b=2 AND c=3  should be  a=1 OR (b=2 AND c=3)
        let ast = QueryParser::parse("SELECT * FROM T WHERE a = 1 OR b = 2 AND c = 3").unwrap();
        let filter = extract_filter(&ast).as_ref().unwrap();
        match filter {
            FilterExpr::Or(left, right) => {
                // left = a=1
                assert!(matches!(left.as_ref(), FilterExpr::Eq(col, _) if col == "a"));
                // right = (b=2 AND c=3)
                match right.as_ref() {
                    FilterExpr::And(b_left, b_right) => {
                        assert!(matches!(b_left.as_ref(), FilterExpr::Eq(col, _) if col == "b"));
                        assert!(matches!(b_right.as_ref(), FilterExpr::Eq(col, _) if col == "c"));
                    }
                    other => panic!("expected And on right, got {:?}", other),
                }
            }
            other => panic!("expected Or at top, got {:?}", other),
        }
    }

    #[test]
    fn test_multiple_and_chains_correctly() {
        // a=1 AND b=2 AND c=3  should be  (a=1 AND b=2) AND c=3
        let ast = QueryParser::parse("SELECT * FROM T WHERE a = 1 AND b = 2 AND c = 3").unwrap();
        let filter = extract_filter(&ast).as_ref().unwrap();
        match filter {
            FilterExpr::And(left, right) => {
                assert!(matches!(right.as_ref(), FilterExpr::Eq(col, _) if col == "c"));
                match left.as_ref() {
                    FilterExpr::And(l2, r2) => {
                        assert!(matches!(l2.as_ref(), FilterExpr::Eq(col, _) if col == "a"));
                        assert!(matches!(r2.as_ref(), FilterExpr::Eq(col, _) if col == "b"));
                    }
                    other => panic!("expected nested And, got {:?}", other),
                }
            }
            other => panic!("expected And at top, got {:?}", other),
        }
    }

    #[test]
    fn test_or_left_associative() {
        // a=1 OR b=2 OR c=3  should be  (a=1 OR b=2) OR c=3
        let ast = QueryParser::parse("SELECT * FROM T WHERE a = 1 OR b = 2 OR c = 3").unwrap();
        let filter = extract_filter(&ast).as_ref().unwrap();
        match filter {
            FilterExpr::Or(left, right) => {
                assert!(matches!(right.as_ref(), FilterExpr::Eq(col, _) if col == "c"));
                match left.as_ref() {
                    FilterExpr::Or(l2, r2) => {
                        assert!(matches!(l2.as_ref(), FilterExpr::Eq(col, _) if col == "a"));
                        assert!(matches!(r2.as_ref(), FilterExpr::Eq(col, _) if col == "b"));
                    }
                    other => panic!("expected nested Or, got {:?}", other),
                }
            }
            other => panic!("expected Or at top, got {:?}", other),
        }
    }

    #[test]
    fn test_mixed_and_or_precedence() {
        // a=1 AND b=2 OR c=3 AND d=4  should be  (a=1 AND b=2) OR (c=3 AND d=4)
        let ast =
            QueryParser::parse("SELECT * FROM T WHERE a = 1 AND b = 2 OR c = 3 AND d = 4").unwrap();
        let filter = extract_filter(&ast).as_ref().unwrap();
        match filter {
            FilterExpr::Or(left, right) => {
                match left.as_ref() {
                    FilterExpr::And(l, r) => {
                        assert!(matches!(l.as_ref(), FilterExpr::Eq(col, _) if col == "a"));
                        assert!(matches!(r.as_ref(), FilterExpr::Eq(col, _) if col == "b"));
                    }
                    other => panic!("expected And on left, got {:?}", other),
                }
                match right.as_ref() {
                    FilterExpr::And(l, r) => {
                        assert!(matches!(l.as_ref(), FilterExpr::Eq(col, _) if col == "c"));
                        assert!(matches!(r.as_ref(), FilterExpr::Eq(col, _) if col == "d"));
                    }
                    other => panic!("expected And on right, got {:?}", other),
                }
            }
            other => panic!("expected Or at top, got {:?}", other),
        }
    }

    #[test]
    fn test_parenthesized_or_overrides_precedence() {
        // (a=1 OR b=2) AND c=3  should be  (a=1 OR b=2) AND c=3
        let ast = QueryParser::parse("SELECT * FROM T WHERE (a = 1 OR b = 2) AND c = 3").unwrap();
        let filter = extract_filter(&ast).as_ref().unwrap();
        match filter {
            FilterExpr::And(left, right) => {
                assert!(matches!(right.as_ref(), FilterExpr::Eq(col, _) if col == "c"));
                match left.as_ref() {
                    FilterExpr::Or(l, r) => {
                        assert!(matches!(l.as_ref(), FilterExpr::Eq(col, _) if col == "a"));
                        assert!(matches!(r.as_ref(), FilterExpr::Eq(col, _) if col == "b"));
                    }
                    other => panic!("expected Or inside parens, got {:?}", other),
                }
            }
            other => panic!("expected And at top, got {:?}", other),
        }
    }

    // ===== Empty String vs NULL Tests =====

    #[test]
    fn test_empty_string_not_null() {
        // INSERT INTO T (col) VALUES ('') should store empty string, not NULL
        let ast = QueryParser::parse("INSERT INTO T (col) VALUES ('')").unwrap();
        match ast {
            QueryAst::Insert { values, .. } => {
                assert_eq!(values.len(), 1);
                match &values[0] {
                    LiteralValue::String(s) => assert_eq!(s, ""),
                    other => panic!("expected String(''), got {:?}", other),
                }
            }
            _ => panic!("expected Insert"),
        }
    }

    #[test]
    fn test_null_still_works() {
        let ast = QueryParser::parse("INSERT INTO T (col) VALUES (NULL)").unwrap();
        match ast {
            QueryAst::Insert { values, .. } => {
                assert_eq!(values.len(), 1);
                assert!(matches!(&values[0], LiteralValue::Null));
            }
            _ => panic!("expected Insert"),
        }
    }

    #[test]
    fn test_where_empty_string_literal() {
        let ast = QueryParser::parse("SELECT * FROM T WHERE name = ''").unwrap();
        match &ast {
            QueryAst::Select { filter, .. } => {
                let f = filter.as_ref().unwrap();
                match f {
                    FilterExpr::Eq(col, LiteralValue::String(val)) => {
                        assert_eq!(col, "name");
                        assert_eq!(val, "");
                    }
                    other => panic!("expected Eq with empty string, got {:?}", other),
                }
            }
            _ => panic!("expected Select"),
        }
    }

    #[test]
    fn test_where_multibyte_string_literal() {
        let ast = QueryParser::parse("SELECT * FROM T WHERE name = '柴辛注射液'").unwrap();
        match &ast {
            QueryAst::Select { filter, .. } => {
                let f = filter.as_ref().unwrap();
                match f {
                    FilterExpr::Eq(col, LiteralValue::String(val)) => {
                        assert_eq!(col, "name");
                        assert_eq!(val, "柴辛注射液");
                    }
                    other => panic!("expected Eq with multibyte string, got {:?}", other),
                }
            }
            _ => panic!("expected Select"),
        }
    }

    #[test]
    fn test_where_multibyte_and_conjunct_no_panic() {
        // Regression: first_atom_end used byte-index slicing that panicked
        // when " AND " offset fell inside a multi-byte UTF-8 character.
        let ast = QueryParser::parse(
            "SELECT * FROM T WHERE name = '柴辛注射液' AND company LIKE '%民星%'",
        )
        .unwrap();
        match &ast {
            QueryAst::Select { filter, .. } => match filter.as_ref().unwrap() {
                FilterExpr::And(left, right) => {
                    match left.as_ref() {
                        FilterExpr::Eq(col, _) => assert_eq!(col, "name"),
                        other => panic!("left: expected Eq(name), got {:?}", other),
                    }
                    match right.as_ref() {
                        FilterExpr::Like(col, _) => assert_eq!(col, "company"),
                        other => panic!("right: expected Like(company), got {:?}", other),
                    }
                }
                other => panic!("expected And, got {:?}", other),
            },
            _ => panic!("expected Select"),
        }
    }

    // ===== Parenthesis Matching Tests =====

    #[test]
    fn test_find_matching_paren_simple_skips_quoted() {
        // VALUES ('hello(world)', 42) should match the outer parens correctly
        let input = "('hello(world)', 42)";
        let result = QueryParser::find_matching_paren_simple(input).unwrap();
        assert_eq!(result, input.len() - 1, "should match the last )");
    }

    #[test]
    fn test_find_matching_paren_skips_single_quoted() {
        let input = "(a, ')', b)";
        let result = QueryParser::find_matching_paren(input).unwrap();
        assert_eq!(result, input.len() - 1);
    }

    #[test]
    fn test_find_matching_paren_skips_double_quoted() {
        let input = "(a, \")\", b)";
        let result = QueryParser::find_matching_paren(input).unwrap();
        assert_eq!(result, input.len() - 1);
    }

    #[test]
    fn test_insert_with_parens_in_string() {
        // INSERT INTO T (col) VALUES ('hello(world)') should parse correctly
        let ast = QueryParser::parse("INSERT INTO T (col) VALUES ('hello(world)')").unwrap();
        match ast {
            QueryAst::Insert { values, .. } => {
                assert_eq!(values.len(), 1);
                match &values[0] {
                    LiteralValue::String(s) => assert_eq!(s, "hello(world)"),
                    other => panic!("expected String, got {:?}", other),
                }
            }
            _ => panic!("expected Insert"),
        }
    }

    #[test]
    fn test_select_where_string_with_parens() {
        let ast = QueryParser::parse("SELECT * FROM T WHERE name = 'foo(bar)'").unwrap();
        match &ast {
            QueryAst::Select { filter, .. } => {
                let f = filter.as_ref().unwrap();
                match f {
                    FilterExpr::Eq(col, LiteralValue::String(val)) => {
                        assert_eq!(col, "name");
                        assert_eq!(val, "foo(bar)");
                    }
                    other => panic!("expected Eq, got {:?}", other),
                }
            }
            _ => panic!("expected Select"),
        }
    }

    // ===== Quoted Identifier Tests =====

    #[test]
    fn test_parse_word_double_quoted() {
        let (word, rest) = QueryParser::parse_word("\"My Table\" extra").unwrap();
        assert_eq!(word, "My Table");
        assert_eq!(rest, "extra");
    }

    #[test]
    fn test_parse_word_bracket_quoted() {
        let (word, rest) = QueryParser::parse_word("[My Table] extra").unwrap();
        assert_eq!(word, "My Table");
        assert_eq!(rest, "extra");
    }

    #[test]
    fn test_select_from_quoted_table() {
        let ast = QueryParser::parse("SELECT * FROM \"My Table\"").unwrap();
        match ast {
            QueryAst::Select { from, .. } => assert_eq!(from, "My Table"),
            _ => panic!("expected Select"),
        }
    }

    #[test]
    fn test_insert_quoted_columns() {
        let ast = QueryParser::parse("INSERT INTO Person (\"name\", \"age\") VALUES ('Alice', 30)")
            .unwrap();
        match ast {
            QueryAst::Insert { class, columns, .. } => {
                assert_eq!(class, "Person");
                assert_eq!(columns, vec!["name", "age"]);
            }
            _ => panic!("expected Insert"),
        }
    }

    #[test]
    fn test_update_quoted_columns() {
        let ast =
            QueryParser::parse("UPDATE Person SET \"name\" = 'Bob' WHERE \"id\" = 1").unwrap();
        match ast {
            QueryAst::Update {
                class, assignments, ..
            } => {
                assert_eq!(class, "Person");
                assert_eq!(assignments[0].0, "name");
            }
            _ => panic!("expected Update"),
        }
    }

    /// Bare identifiers on SET RHS are column refs; quoted strings stay literals.
    #[test]
    fn test_update_set_column_copy() {
        let ast =
            QueryParser::parse("UPDATE T SET synonym = synonyms WHERE synonym IS NULL").unwrap();
        match ast {
            QueryAst::Update {
                class, assignments, ..
            } => {
                assert_eq!(class, "T");
                match &assignments[0].1 {
                    LiteralValue::Column(src) => assert_eq!(src, "synonyms"),
                    other => panic!("expected Column ref, got {:?}", other),
                }
            }
            _ => panic!("expected Update"),
        }

        let ast = QueryParser::parse("UPDATE T SET synonym = 'synonyms'").unwrap();
        match ast {
            QueryAst::Update { assignments, .. } => match &assignments[0].1 {
                LiteralValue::String(s) => assert_eq!(s, "synonyms"),
                other => panic!("expected String literal, got {:?}", other),
            },
            _ => panic!("expected Update"),
        }
    }

    /// Function-call expressions on SET RHS must be rejected, not silently
    /// coerced to a column name (which made the executor write Null).
    #[test]
    fn test_update_set_expression_rejected() {
        let err = QueryParser::parse(
            "UPDATE T SET uniprot_id = REPLACE(id, 'sembio::Protein::', '') WHERE id = 'x'",
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("unsupported expression"),
            "expected expression rejection, got: {}",
            err
        );

        // Other punctuation-bearing RHS forms must also be rejected.
        assert!(QueryParser::parse("UPDATE T SET a = b + c").is_err());
        assert!(QueryParser::parse("UPDATE T SET a = f(b)").is_err());
    }

    #[test]
    fn test_where_rhs_dotted_identifier_is_column_ref() {
        // Cross-table predicate: rhs must become a column reference, not the
        // literal string "a.y".
        let ast =
            QueryParser::parse("SELECT * FROM a JOIN b ON b.id = a.id WHERE b.x = a.y").unwrap();
        match &ast {
            QueryAst::Select { filter, .. } => match filter.as_ref().unwrap() {
                FilterExpr::Eq(col, LiteralValue::Column(name)) => {
                    assert_eq!(col, "b.x");
                    assert_eq!(name, "a.y");
                }
                other => panic!("expected Eq with Column rhs, got {:?}", other),
            },
            _ => panic!("expected select"),
        }

        // Quoted strings stay strings even when they contain a dot.
        let ast = QueryParser::parse("SELECT * FROM a WHERE b.x = 'a.y'").unwrap();
        match &ast {
            QueryAst::Select { filter, .. } => match filter.as_ref().unwrap() {
                FilterExpr::Eq(_, LiteralValue::String(s)) => assert_eq!(s, "a.y"),
                other => panic!("expected Eq with String rhs, got {:?}", other),
            },
            _ => panic!("expected select"),
        }

        // Double-quoted names are identifiers (OntoQL round-trips column refs
        // as `"a.b"`), so they must promote to column references too.
        let ast = QueryParser::parse("SELECT * FROM a WHERE b.x = \"a.y\"").unwrap();
        match &ast {
            QueryAst::Select { filter, .. } => match filter.as_ref().unwrap() {
                FilterExpr::Eq(_, LiteralValue::Column(name)) => assert_eq!(name, "a.y"),
                other => panic!("expected Eq with Column rhs, got {:?}", other),
            },
            _ => panic!("expected select"),
        }

        // Bare words without a dot stay strings (e.g. GO ids as values).
        let ast = QueryParser::parse("SELECT * FROM a WHERE b.x = GO:0005575").unwrap();
        match &ast {
            QueryAst::Select { filter, .. } => match filter.as_ref().unwrap() {
                FilterExpr::Eq(_, LiteralValue::String(s)) => assert_eq!(s, "GO:0005575"),
                other => panic!("expected Eq with String rhs, got {:?}", other),
            },
            _ => panic!("expected select"),
        }
    }

    // ===== LIKE Pattern Quote Escaping Tests =====

    #[test]
    fn test_like_pattern_with_single_quote() {
        // LIKE pattern containing a single quote should be handled
        let ast = QueryParser::parse("SELECT * FROM T WHERE name LIKE '%test%'").unwrap();
        match &ast {
            QueryAst::Select { filter, .. } => {
                let f = filter.as_ref().unwrap();
                match f {
                    FilterExpr::Like(col, pat) => {
                        assert_eq!(col, "name");
                        assert_eq!(pat, "%test%");
                    }
                    other => panic!("expected Like, got {:?}", other),
                }
            }
            _ => panic!("expected Select"),
        }
    }

    // ===== NOT LIKE / NOT BETWEEN / NOT IN parsing =====
    // Regression: `smiles NOT LIKE '%.%'` used to parse the column as
    // `"smiles NOT"` and therefore match zero rows.

    #[test]
    fn test_not_like_parses_column_without_not() {
        let ast = QueryParser::parse("SELECT * FROM T WHERE smiles NOT LIKE '%.%'").unwrap();
        match &ast {
            QueryAst::Select { filter, .. } => match filter.as_ref().unwrap() {
                FilterExpr::Not(inner) => match inner.as_ref() {
                    FilterExpr::Like(col, pat) => {
                        assert_eq!(col, "smiles");
                        assert_eq!(pat, "%.%");
                    }
                    other => panic!("expected Like inside Not, got {:?}", other),
                },
                other => panic!("expected Not(Like), got {:?}", other),
            },
            _ => panic!("expected Select"),
        }
    }

    #[test]
    fn test_not_between_parses_column_without_not() {
        let ast = QueryParser::parse("SELECT * FROM T WHERE x NOT BETWEEN 1 AND 5").unwrap();
        match &ast {
            QueryAst::Select { filter, .. } => match filter.as_ref().unwrap() {
                FilterExpr::Not(inner) => match inner.as_ref() {
                    FilterExpr::Between(col, _, _) => assert_eq!(col, "x"),
                    other => panic!("expected Between inside Not, got {:?}", other),
                },
                other => panic!("expected Not(Between), got {:?}", other),
            },
            _ => panic!("expected Select"),
        }
    }

    #[test]
    fn test_not_in_parses_column_without_not() {
        let ast = QueryParser::parse("SELECT * FROM T WHERE id NOT IN ('a', 'b')").unwrap();
        match &ast {
            QueryAst::Select { filter, .. } => match filter.as_ref().unwrap() {
                FilterExpr::Not(inner) => match inner.as_ref() {
                    FilterExpr::In(col, vals) => {
                        assert_eq!(col, "id");
                        assert_eq!(vals.len(), 2);
                    }
                    other => panic!("expected In inside Not, got {:?}", other),
                },
                other => panic!("expected Not(In), got {:?}", other),
            },
            _ => panic!("expected Select"),
        }
    }

    /// Regression: `a AND b IS NULL` used to let the IS-NULL detector see the
    /// ` IS ` of the SECOND conjunct and take the whole first term as a column
    /// name (which, for IS NULL, matches every row).
    #[test]
    fn test_and_is_null_second_conjunct_not_swallowed() {
        let ast = QueryParser::parse("SELECT * FROM T WHERE smiles NOT LIKE '%.%' AND fp IS NULL")
            .unwrap();
        match &ast {
            QueryAst::Select { filter, .. } => match filter.as_ref().unwrap() {
                FilterExpr::And(left, right) => {
                    match left.as_ref() {
                        FilterExpr::Not(inner) => match inner.as_ref() {
                            FilterExpr::Like(col, _) => assert_eq!(col, "smiles"),
                            other => panic!("left: expected Not(Like), got {:?}", other),
                        },
                        other => panic!("left: expected Not(Like), got {:?}", other),
                    }
                    match right.as_ref() {
                        FilterExpr::IsNull(col) => assert_eq!(col, "fp"),
                        other => panic!("right: expected IsNull(fp), got {:?}", other),
                    }
                }
                other => panic!("expected And, got {:?}", other),
            },
            _ => panic!("expected Select"),
        }
    }

    #[test]
    fn test_and_is_not_null_second_conjunct() {
        let ast =
            QueryParser::parse("SELECT * FROM T WHERE smiles NOT LIKE '%.%' AND fp IS NOT NULL")
                .unwrap();
        match &ast {
            QueryAst::Select { filter, .. } => match filter.as_ref().unwrap() {
                FilterExpr::And(_, right) => match right.as_ref() {
                    FilterExpr::IsNotNull(col) => assert_eq!(col, "fp"),
                    other => panic!("expected IsNotNull(fp), got {:?}", other),
                },
                other => panic!("expected And, got {:?}", other),
            },
            _ => panic!("expected Select"),
        }
    }

    #[test]
    fn test_and_comparison_second_conjunct_not_swallowed() {
        let ast = QueryParser::parse("SELECT * FROM T WHERE a > 900 AND name = 'iPhone'").unwrap();
        match &ast {
            QueryAst::Select { filter, .. } => match filter.as_ref().unwrap() {
                FilterExpr::And(left, right) => {
                    match left.as_ref() {
                        FilterExpr::Gt(col, _) => assert_eq!(col, "a"),
                        other => panic!("left: expected Gt(a), got {:?}", other),
                    }
                    match right.as_ref() {
                        FilterExpr::Eq(col, _) => assert_eq!(col, "name"),
                        other => panic!("right: expected Eq(name), got {:?}", other),
                    }
                }
                other => panic!("expected And, got {:?}", other),
            },
            _ => panic!("expected Select"),
        }
    }

    #[test]
    fn test_compact_vector_index_parses() {
        let ast = QueryParser::parse("COMPACT VECTOR INDEX ON sembio.Compound (fp)").unwrap();
        match ast {
            QueryAst::CompactVectorIndex { class, column } => {
                assert_eq!(class, "sembio.Compound");
                assert_eq!(column, "fp");
            }
            other => panic!("expected CompactVectorIndex, got {:?}", other),
        }
    }

    #[test]
    fn test_not_like_with_and_chain() {
        let ast = QueryParser::parse("SELECT * FROM T WHERE fp IS NULL AND smiles NOT LIKE '%.%'")
            .unwrap();
        match &ast {
            QueryAst::Select { filter, .. } => match filter.as_ref().unwrap() {
                FilterExpr::And(_, right) => match right.as_ref() {
                    FilterExpr::Not(inner) => match inner.as_ref() {
                        FilterExpr::Like(col, _) => assert_eq!(col, "smiles"),
                        other => panic!("expected Like inside Not, got {:?}", other),
                    },
                    other => panic!("expected Not on right of And, got {:?}", other),
                },
                other => panic!("expected And, got {:?}", other),
            },
            _ => panic!("expected Select"),
        }
    }

    // ===== GRAPH ANALYZE Tests =====

    #[test]
    fn test_parse_graph_analyze_pagerank() {
        let ast = QueryParser::parse("GRAPH ANALYZE pagerank FROM treats").unwrap();
        match ast {
            QueryAst::GraphAnalyze {
                algorithm,
                relation_type,
                params,
            } => {
                assert_eq!(algorithm, "pagerank");
                assert_eq!(relation_type, "treats");
                assert!(params.damping_factor.is_none()); // default
            }
            _ => panic!("expected GraphAnalyze"),
        }
    }

    #[test]
    fn test_parse_graph_analyze_pagerank_with_params() {
        let ast = QueryParser::parse(
            "GRAPH ANALYZE pagerank FROM treats DAMPING 0.9 ITERATIONS 200 TOLERANCE 1e-8",
        )
        .unwrap();
        match ast {
            QueryAst::GraphAnalyze {
                algorithm,
                relation_type,
                params,
            } => {
                assert_eq!(algorithm, "pagerank");
                assert_eq!(relation_type, "treats");
                assert_eq!(params.damping_factor, Some(0.9));
                assert_eq!(params.max_iterations, Some(200));
                assert_eq!(params.tolerance, Some(1e-8));
            }
            _ => panic!("expected GraphAnalyze"),
        }
    }

    #[test]
    fn test_parse_graph_analyze_connected_components() {
        let ast = QueryParser::parse("GRAPH ANALYZE connected_components FROM causes").unwrap();
        match ast {
            QueryAst::GraphAnalyze {
                algorithm,
                relation_type,
                ..
            } => {
                assert_eq!(algorithm, "connected_components");
                assert_eq!(relation_type, "causes");
            }
            _ => panic!("expected GraphAnalyze"),
        }
    }

    #[test]
    fn test_parse_graph_analyze_betweenness() {
        let ast = QueryParser::parse("GRAPH ANALYZE betweenness_centrality FROM treats").unwrap();
        match ast {
            QueryAst::GraphAnalyze {
                algorithm,
                relation_type,
                ..
            } => {
                assert_eq!(algorithm, "betweenness_centrality");
                assert_eq!(relation_type, "treats");
            }
            _ => panic!("expected GraphAnalyze"),
        }
    }

    #[test]
    fn test_parse_graph_analyze_subgraph_with_labels() {
        let ast =
            QueryParser::parse("GRAPH ANALYZE subgraph_extraction FROM treats LABELS Drug,Disease")
                .unwrap();
        match ast {
            QueryAst::GraphAnalyze {
                algorithm,
                relation_type,
                params,
            } => {
                assert_eq!(algorithm, "subgraph_extraction");
                assert_eq!(relation_type, "treats");
                assert_eq!(
                    params.vertex_labels,
                    Some(vec!["Drug".to_string(), "Disease".to_string()])
                );
            }
            _ => panic!("expected GraphAnalyze"),
        }
    }

    #[test]
    fn test_parse_graph_analyze_is_read_only() {
        let ast = QueryParser::parse("GRAPH ANALYZE pagerank FROM treats").unwrap();
        assert!(ast.is_read_only());
    }

    #[test]
    fn test_graph_edge_bare_identifier_is_label() {
        // Regression: `-[triggers]->` (no colon) was parsed as a bare edge
        // VARIABLE with no label — the edge silently matched nothing and
        // GRAPH MATCH returned empty rows.
        let ast = QueryParser::parse(
            "GRAPH MATCH (e:Event) -[triggers]-> (w:WorkOrder) RETURN e.id, w.id",
        )
        .unwrap();
        match &ast {
            QueryAst::GraphMatch { pattern, .. } => {
                assert_eq!(pattern.edges.len(), 1);
                assert_eq!(
                    pattern.edges[0].label.as_deref(),
                    Some("triggers"),
                    "bare identifier in -[...]-> must be the edge label"
                );
            }
            other => panic!("expected GraphMatch, got {:?}", other),
        }
        // Canonical var:label form is unchanged.
        let ast =
            QueryParser::parse("GRAPH MATCH (e:Event) -[r:triggers]-> (w:WorkOrder) RETURN e.id")
                .unwrap();
        match &ast {
            QueryAst::GraphMatch { pattern, .. } => {
                assert_eq!(pattern.edges[0].label.as_deref(), Some("triggers"));
            }
            other => panic!("expected GraphMatch, got {:?}", other),
        }
    }

    // ===== Hybrid Query Tests =====

    #[test]
    fn test_parse_hybrid_select_from_graph_match() {
        let ast = QueryParser::parse(
            "SELECT * FROM (GRAPH MATCH (d:Drug) -[e:treats]-> (dis:Disease) RETURN d.id, dis.id)",
        )
        .unwrap();
        match ast {
            QueryAst::Select { from, .. } => {
                assert!(
                    from.starts_with("__subquery__:"),
                    "FROM should be a subquery, got: {}",
                    from
                );
            }
            _ => panic!("expected Select, got {:?}", ast),
        }
    }

    #[test]
    fn test_parse_hybrid_select_with_where() {
        let ast = QueryParser::parse(
            "SELECT * FROM (GRAPH MATCH (d:Drug) -[e:treats]-> (dis:Disease) RETURN d.id) WHERE d.name = 'Aspirin'"
        ).unwrap();
        match ast {
            QueryAst::Select { from, filter, .. } => {
                assert!(from.starts_with("__subquery__:"));
                assert!(filter.is_some(), "WHERE clause should be parsed");
            }
            _ => panic!("expected Select"),
        }
    }

    #[test]
    fn test_parse_hybrid_select_with_alias() {
        let ast = QueryParser::parse(
            "SELECT * FROM (GRAPH MATCH (d:Drug) -[e:treats]-> (dis:Disease) RETURN d.id) AS results"
        ).unwrap();
        match ast {
            QueryAst::Select {
                from, from_alias, ..
            } => {
                assert!(from.starts_with("__subquery__:"));
                assert_eq!(from_alias, Some("results".to_string()));
            }
            _ => panic!("expected Select"),
        }
    }

    #[test]
    fn test_parse_rotate_token() {
        match QueryParser::parse("ROTATE TOKEN alice").unwrap() {
            QueryAst::RotateToken { id } => assert_eq!(id, "alice"),
            other => panic!("expected RotateToken, got {other:?}"),
        }
        assert!(QueryParser::parse("ROTATE TOKEN").is_err());
        assert!(QueryParser::parse("ROTATE TOKEN a b").is_err());
        // Policy plane: no data object access (gated by the admin gate).
        assert!(QueryParser::parse("ROTATE TOKEN alice")
            .unwrap()
            .required_action()
            .is_none());
    }

    /// M2 T4.1: `ONLY` parses onto CLASS targets only (design §7.1) —
    /// it stops `is_a` subclass expansion, so a namespace cascade rejects it.
    #[test]
    fn test_parse_grant_revoke_only() {
        use onto_core::policy::{Action, ObjectRef};

        // CLASS target + ONLY → flag set; bare class name lands in _default.
        match QueryParser::parse("GRANT READ ON CLASS ns.C ONLY TO r").unwrap() {
            QueryAst::GrantPrivilege {
                action,
                object,
                role,
                only,
                props,
                with_grant_option,
            } => {
                assert_eq!(action, Action::Read);
                assert_eq!(
                    object,
                    ObjectRef::Class {
                        ns: "ns".into(),
                        class: "C".into()
                    }
                );
                assert_eq!(role, "r");
                assert!(only);
                assert!(props.is_empty());
                assert!(!with_grant_option);
            }
            other => panic!("expected GrantPrivilege, got {other:?}"),
        }
        match QueryParser::parse("GRANT READ ON CLASS C ONLY TO r").unwrap() {
            QueryAst::GrantPrivilege { object, only, .. } => {
                assert_eq!(
                    object,
                    ObjectRef::Class {
                        ns: "_default".into(),
                        class: "C".into()
                    }
                );
                assert!(only);
            }
            other => panic!("expected GrantPrivilege, got {other:?}"),
        }
        // No ONLY → flag stays false (M1 parse shape unchanged).
        match QueryParser::parse("GRANT READ ON CLASS ns.C TO r").unwrap() {
            QueryAst::GrantPrivilege { only, .. } => assert!(!only),
            other => panic!("expected GrantPrivilege, got {other:?}"),
        }
        // REVOKE is symmetric: ONLY limits the carve-out to the class itself.
        match QueryParser::parse("REVOKE READ ON CLASS ns.C ONLY FROM r").unwrap() {
            QueryAst::RevokePrivilege { only, .. } => assert!(only),
            other => panic!("expected RevokePrivilege, got {other:?}"),
        }
        match QueryParser::parse("REVOKE READ ON CLASS ns.C FROM r").unwrap() {
            QueryAst::RevokePrivilege { only, .. } => assert!(!only),
            other => panic!("expected RevokePrivilege, got {other:?}"),
        }
        // NAMESPACE target + ONLY is a hard error (cascade ≠ is_a inheritance).
        let err = QueryParser::parse("GRANT READ ON NAMESPACE x ONLY TO r").unwrap_err();
        assert!(
            err.to_string()
                .contains("ONLY is only valid on CLASS grants"),
            "err: {err}"
        );
        let err = QueryParser::parse("REVOKE READ ON NAMESPACE x ONLY FROM r").unwrap_err();
        assert!(
            err.to_string()
                .contains("ONLY is only valid on CLASS grants"),
            "err: {err}"
        );
    }

    /// M2 T4.5: `WITH GRANT OPTION` (design §5/§18.3) is a trailing GRANT
    /// flag on any object kind — it marks the grant as delegable.
    #[test]
    fn test_parse_grant_with_grant_option() {
        // Trailing flag sets the bit on every object kind.
        match QueryParser::parse("GRANT READ ON CLASS ns.C TO r WITH GRANT OPTION").unwrap() {
            QueryAst::GrantPrivilege {
                role,
                with_grant_option,
                ..
            } => {
                assert_eq!(role, "r");
                assert!(with_grant_option);
            }
            other => panic!("expected GrantPrivilege, got {other:?}"),
        }
        match QueryParser::parse("GRANT READ ON NAMESPACE x TO r WITH GRANT OPTION").unwrap() {
            QueryAst::GrantPrivilege {
                with_grant_option, ..
            } => assert!(with_grant_option),
            other => panic!("expected GrantPrivilege, got {other:?}"),
        }
        match QueryParser::parse("GRANT INFER ON RULE treats-inheritance TO r WITH GRANT OPTION")
            .unwrap()
        {
            QueryAst::GrantPrivilege {
                with_grant_option, ..
            } => assert!(with_grant_option),
            other => panic!("expected GrantPrivilege, got {other:?}"),
        }
        // Case-insensitive tail; composes with ONLY and property lists.
        match QueryParser::parse("GRANT WRITE ON CLASS C(a, b) ONLY TO r with grant option")
            .unwrap()
        {
            QueryAst::GrantPrivilege {
                only,
                props,
                with_grant_option,
                ..
            } => {
                assert!(only);
                assert_eq!(props, vec!["a".to_string(), "b".to_string()]);
                assert!(with_grant_option);
            }
            other => panic!("expected GrantPrivilege, got {other:?}"),
        }
        // Absent tail keeps the M1 parse shape.
        match QueryParser::parse("GRANT READ ON CLASS ns.C TO r").unwrap() {
            QueryAst::GrantPrivilege {
                with_grant_option, ..
            } => assert!(!with_grant_option),
            other => panic!("expected GrantPrivilege, got {other:?}"),
        }
        // Malformed tails are hard errors — no silent role-name absorption.
        for bad in [
            "GRANT READ ON CLASS C TO r WITH",
            "GRANT READ ON CLASS C TO r WITH GRANT",
            "GRANT READ ON CLASS C TO r WITH ADMIN OPTION",
            "GRANT READ ON CLASS C TO r WITH GRANT OPTION EXTRA",
            "GRANT READ ON CLASS C TO r garbage",
        ] {
            assert!(QueryParser::parse(bad).is_err(), "should reject: {bad}");
        }
        // REVOKE has no delegation tail — trailing input is rejected too.
        assert!(QueryParser::parse("REVOKE READ ON CLASS C FROM r WITH GRANT OPTION").is_err());
        assert!(QueryParser::parse("REVOKE READ ON CLASS C FROM r garbage").is_err());
    }

    /// M2 T4.2: property lists (design §7.2) narrow a CLASS grant to the
    /// named columns — `GRANT READ ON CLASS X(a, b)`; NAMESPACE rejects them.
    #[test]
    fn test_parse_grant_revoke_property_list() {
        use onto_core::policy::{Action, ObjectRef};

        match QueryParser::parse("GRANT READ ON CLASS ns.C(a, b) TO r").unwrap() {
            QueryAst::GrantPrivilege {
                action,
                object,
                role,
                only,
                props,
                with_grant_option,
            } => {
                assert_eq!(action, Action::Read);
                assert_eq!(
                    object,
                    ObjectRef::Class {
                        ns: "ns".into(),
                        class: "C".into()
                    }
                );
                assert_eq!(role, "r");
                assert!(!only);
                assert_eq!(props, vec!["a".to_string(), "b".to_string()]);
                assert!(!with_grant_option);
            }
            other => panic!("expected GrantPrivilege, got {other:?}"),
        }
        // Property list + ONLY compose; bare class names land in _default.
        match QueryParser::parse("GRANT WRITE ON CLASS C(x) ONLY TO r").unwrap() {
            QueryAst::GrantPrivilege {
                object,
                only,
                props,
                ..
            } => {
                assert_eq!(
                    object,
                    ObjectRef::Class {
                        ns: "_default".into(),
                        class: "C".into()
                    }
                );
                assert!(only);
                assert_eq!(props, vec!["x".to_string()]);
            }
            other => panic!("expected GrantPrivilege, got {other:?}"),
        }
        // REVOKE is symmetric (per-column carve-out).
        match QueryParser::parse("REVOKE READ ON CLASS ns.C(secret) FROM r").unwrap() {
            QueryAst::RevokePrivilege { props, .. } => {
                assert_eq!(props, vec!["secret".to_string()]);
            }
            other => panic!("expected RevokePrivilege, got {other:?}"),
        }
        // No list → empty props (whole-object grant).
        match QueryParser::parse("GRANT READ ON CLASS ns.C TO r").unwrap() {
            QueryAst::GrantPrivilege { props, .. } => assert!(props.is_empty()),
            other => panic!("expected GrantPrivilege, got {other:?}"),
        }
        // NAMESPACE cascade is not is_a inheritance: property lists rejected.
        let err = QueryParser::parse("GRANT READ ON NAMESPACE x(a) TO r").unwrap_err();
        assert!(
            err.to_string()
                .contains("property lists are only valid on CLASS grants"),
            "err: {err}"
        );
        let err = QueryParser::parse("REVOKE READ ON NAMESPACE x(a) FROM r").unwrap_err();
        assert!(
            err.to_string()
                .contains("property lists are only valid on CLASS grants"),
            "err: {err}"
        );
        // Malformed lists are hard errors.
        assert!(QueryParser::parse("GRANT READ ON CLASS C( TO r").is_err());
        assert!(QueryParser::parse("GRANT READ ON CLASS C() TO r").is_err());
        assert!(QueryParser::parse("GRANT READ ON CLASS C(a b) TO r").is_err());
    }

    /// M2 T4.3: `INFER` action + `ON RULE <r>` target (design §7.3 C —
    /// the per-rule derived-read exemption). Hyphenated rule names survive.
    #[test]
    fn test_parse_grant_infer_on_rule() {
        use onto_core::policy::{Action, ObjectRef};

        match QueryParser::parse("GRANT INFER ON RULE treats-inheritance TO analyst").unwrap() {
            QueryAst::GrantPrivilege {
                action,
                object,
                role,
                only,
                props,
                with_grant_option,
            } => {
                assert_eq!(action, Action::Infer);
                assert_eq!(object, ObjectRef::Rule("treats-inheritance".into()));
                assert_eq!(role, "analyst");
                assert!(!only);
                assert!(props.is_empty());
                assert!(!with_grant_option);
            }
            other => panic!("expected GrantPrivilege, got {other:?}"),
        }
        // INFER also works on CLASS/NAMESPACE targets (strategy A/B capability).
        match QueryParser::parse("GRANT INFER ON CLASS bio.Disease TO analyst").unwrap() {
            QueryAst::GrantPrivilege { action, object, .. } => {
                assert_eq!(action, Action::Infer);
                assert_eq!(
                    object,
                    ObjectRef::Class {
                        ns: "bio".into(),
                        class: "Disease".into()
                    }
                );
            }
            other => panic!("expected GrantPrivilege, got {other:?}"),
        }
        match QueryParser::parse("GRANT INFER ON NAMESPACE bio TO analyst").unwrap() {
            QueryAst::GrantPrivilege { action, object, .. } => {
                assert_eq!(action, Action::Infer);
                assert_eq!(object, ObjectRef::Namespace("bio".into()));
            }
            other => panic!("expected GrantPrivilege, got {other:?}"),
        }
        // REVOKE is symmetric.
        match QueryParser::parse("REVOKE INFER ON RULE treats-inheritance FROM analyst").unwrap() {
            QueryAst::RevokePrivilege {
                action,
                object,
                role,
                ..
            } => {
                assert_eq!(action, Action::Infer);
                assert_eq!(object, ObjectRef::Rule("treats-inheritance".into()));
                assert_eq!(role, "analyst");
            }
            other => panic!("expected RevokePrivilege, got {other:?}"),
        }
        // RULE target: property lists and ONLY are hard errors.
        let err = QueryParser::parse("GRANT INFER ON RULE r(a) TO analyst").unwrap_err();
        assert!(
            err.to_string()
                .contains("property lists are only valid on CLASS grants"),
            "err: {err}"
        );
        let err = QueryParser::parse("GRANT INFER ON RULE r ONLY TO analyst").unwrap_err();
        assert!(
            err.to_string()
                .contains("ONLY is only valid on CLASS grants"),
            "err: {err}"
        );
        // INFER is a known action (READ|WRITE|DDL|INFER error string).
        let err = QueryParser::parse("GRANT FOO ON RULE r TO analyst").unwrap_err();
        assert!(
            err.to_string().contains("READ|WRITE|DDL|INFER"),
            "err: {err}"
        );
    }
}
