//! Source guard: an integer compared with an entity column must state the
//! column's width.
//!
//! sqlx keeps prepared statements per connection, keyed by SQL text, and a
//! cache hit is never re-checked against the parameter types. Two call sites
//! that build the *same* SQL text therefore poison each other as soon as they
//! bind different integer widths — for instance `Column::ParentId.eq(-1)` (a
//! bare literal is `Value::Int`, bound as `int4`) and `Column::ParentId.eq(id)`
//! with an `i64` id (`Value::BigInt`, bound as `int8`). Whichever runs first
//! on a connection fixes the statement; every later call with the other width
//! fails on that connection ("incorrect binary data format in bind parameter
//! N" / "insufficient data left in message") until the pool recycles it.
//!
//! The compiler cannot see this — every width is `Into<Value>` — so this test
//! parses the workspace sources and rejects an integer literal in a column
//! comparison that does not carry the column's Rust type as its suffix
//! (`-1i64`, `0i32`), or that carries a different one. The original failure is
//! pinned end to end, on one physical connection, by
//! `write_integrity_db_test` (section b3).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use syn::{
    Expr, ExprLit, Lit, UnOp,
    visit::{self, Visit},
};

/// sea-query comparison operators that take values (not columns) as arguments.
const COMPARISONS: &[&str] = &[
    "eq",
    "ne",
    "gt",
    "gte",
    "lt",
    "lte",
    "is_in",
    "is_not_in",
    "between",
    "not_between",
];

fn workspace_root() -> PathBuf {
    // tests/rust → workspace root
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries = std::fs::read_dir(dir)
        .unwrap_or_else(|err| panic!("read {}: {err}", dir.display()))
        .map(|entry| entry.expect("directory entry").path())
        .filter(|path| path.file_name().and_then(|n| n.to_str()) != Some("target"))
        .collect::<Vec<_>>();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// `i64`, `Option<i64>`, `Vec<i32>` → the integer type itself.
fn integer_type(mut ty: &syn::Type) -> Option<&syn::Ident> {
    while let syn::Type::Path(path) = ty {
        let segment = path.path.segments.last()?;
        match segment.ident.to_string().as_str() {
            "Option" | "Vec" => {
                let syn::PathArguments::AngleBracketed(args) = &segment.arguments else {
                    return None;
                };
                ty = match args.args.first()? {
                    syn::GenericArgument::Type(inner) => inner,
                    _ => return None,
                };
            },
            "i8" | "i16" | "i32" | "i64" | "u8" | "u16" | "u32" | "u64" => {
                return Some(&segment.ident);
            },
            _ => return None,
        }
    }
    None
}

fn snake_case(variant: &syn::Ident) -> String {
    let mut out = String::new();
    for (index, ch) in variant.to_string().char_indices() {
        if ch.is_ascii_uppercase() {
            if index > 0 {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// column (snake_case) → the Rust integer types it has across every entity.
fn column_types(root: &Path) -> BTreeMap<String, BTreeSet<String>> {
    let mut files = Vec::new();
    rust_files(&root.join("packages/database/src/models"), &mut files);
    let mut types: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for file in &files {
        let source = std::fs::read_to_string(file)
            .unwrap_or_else(|err| panic!("read {}: {err}", file.display()));
        let parsed = syn::parse_file(&source)
            .unwrap_or_else(|err| panic!("parse {}: {err}", file.display()));
        for item in parsed.items {
            let syn::Item::Struct(item) = item else {
                continue;
            };
            if item.ident != "Model" {
                continue;
            }
            for field in item.fields {
                let Some(name) = field.ident.as_ref().map(ToString::to_string) else {
                    continue;
                };
                if let Some(ty) = integer_type(&field.ty) {
                    types.entry(name).or_default().insert(ty.to_string());
                }
            }
        }
    }
    types
}

/// `<anything>::Column::<Variant>` or `Column::<Variant>`.
fn column_variant(path: &syn::Path) -> Option<&syn::Ident> {
    let segments = &path.segments;
    let column = segments.get(segments.len().checked_sub(2)?)?;
    let variant = segments.last()?;
    (column.ident == "Column" && variant.arguments.is_none()).then_some(&variant.ident)
}

/// Column variants mentioned anywhere inside an expression — how a method
/// chain rooted at a column (`Expr::col(Column::X).bit_and(m).ne(0)`) is
/// attributed to that column.
#[derive(Default)]
struct Columns {
    variants: Vec<syn::Ident>,
}

impl<'ast> Visit<'ast> for Columns {
    fn visit_path(&mut self, path: &'ast syn::Path) {
        if let Some(variant) = column_variant(path) {
            self.variants.push(variant.clone());
        }
        visit::visit_path(self, path);
    }
}

/// One-line rendering of a rejected argument.
fn short(expr: &Expr) -> String {
    match expr {
        Expr::Paren(inner) => short(&inner.expr),
        Expr::Group(group) => short(&group.expr),
        Expr::Unary(unary) => format!("-{}", short(&unary.expr)),
        Expr::Lit(ExprLit {
            lit: Lit::Int(value),
            ..
        }) => value.to_string(),
        Expr::Cast(cast) => {
            let ty = match &*cast.ty {
                syn::Type::Path(path) => path
                    .path
                    .segments
                    .last()
                    .map_or_else(|| "_".into(), |seg| seg.ident.to_string()),
                _ => "_".into(),
            };
            format!("{} as {ty}", short(&cast.expr))
        },
        Expr::Array(_) => "[..]".into(),
        Expr::Macro(_) => "vec![..]".into(),
        Expr::Path(path) => path
            .path
            .segments
            .last()
            .map_or_else(|| "_".into(), |seg| seg.ident.to_string()),
        _ => "_".into(),
    }
}

/// Top-level comma-separated items of a `vec!` body as expressions; nested
/// commas sit inside their own groups, so only top-level punctuation splits.
fn comma_separated(tokens: proc_macro2::TokenStream) -> Vec<Expr> {
    let mut items = Vec::new();
    let mut current = proc_macro2::TokenStream::new();
    for token in tokens {
        if matches!(
            &token,
            proc_macro2::TokenTree::Punct(punct) if punct.as_char() == ','
        ) {
            items.push(current);
            current = proc_macro2::TokenStream::new();
            continue;
        }
        current.extend(std::iter::once(token));
    }
    if !current.is_empty() {
        items.push(current);
    }
    items
        .into_iter()
        .filter_map(|item| syn::parse2::<Expr>(item).ok())
        .collect()
}

#[derive(Default)]
struct Offences {
    column_types: BTreeMap<String, BTreeSet<String>>,
    file: String,
    source: String,
    /// Source offset where the lookup of the next `<Variant>.<method>(`
    /// starts; matched calls are visited in source order.
    cursor: usize,
    found: Vec<String>,
}

impl Offences {
    /// The width every entity agrees on for these columns; `None` when the
    /// columns disagree (only the "state a suffix" rule applies then).
    fn expected(&self, variants: &[syn::Ident]) -> Option<String> {
        let mut widths: BTreeSet<String> = BTreeSet::new();
        for variant in variants {
            widths.extend(self.column_types.get(&snake_case(variant))?.iter().cloned());
        }
        match widths.iter().collect::<Vec<_>>()[..] {
            [only] => Some(only.clone()),
            _ => None,
        }
    }

    /// 1-based source line of the column a rejected comparison belongs to,
    /// looking from the cursor on; the cursor then moves past that column.
    /// `0` when the text is not found. The comparison is the chain that starts
    /// at the column, i.e. the next `.method(` before any statement separator.
    fn call_line(&mut self, variant: &syn::Ident, method: &syn::Ident) -> usize {
        let variant = variant.to_string();
        let method = format!(".{method}(");
        let mut from = self.cursor;
        while let Some(offset) = self.source[from..].find(&variant) {
            let at = from + offset;
            let chain = &self.source[at..];
            let end = chain.find(';').unwrap_or(chain.len());
            if let Some(offset) = chain[..end].find(&method) {
                self.cursor = at + variant.len();
                return self.source[..at + offset].lines().count();
            }
            from = at + variant.len();
        }
        0
    }

    fn note(&mut self, arg: &Expr, reason: &str, line: usize) {
        assert!(
            line > 0,
            "source position of `{}` not found in {}",
            short(arg),
            self.file
        );
        self.found
            .push(format!("{}:{line}: {reason}: `{}`", self.file, short(arg)));
    }

    fn check_arg(&mut self, arg: &Expr, expected: Option<&str>, line: usize) {
        match arg {
            Expr::Paren(inner) => self.check_arg(&inner.expr, expected, line),
            Expr::Group(group) => self.check_arg(&group.expr, expected, line),
            Expr::Unary(unary) if matches!(unary.op, UnOp::Neg(_)) => {
                self.check_arg(&unary.expr, expected, line);
            },
            Expr::Lit(ExprLit {
                lit: Lit::Int(value),
                ..
            }) => {
                let suffix = value.suffix();
                if suffix.is_empty() {
                    self.note(
                        arg,
                        "bare integer literal; suffix it with the column's type",
                        line,
                    );
                } else if let Some(expected) = expected
                    && suffix != expected
                {
                    self.note(
                        arg,
                        &format!("bound as {suffix} but the column is {expected}"),
                        line,
                    );
                }
            },
            Expr::Array(array) => {
                for item in &array.elems {
                    self.check_arg(item, expected, line);
                }
            },
            Expr::Reference(reference) => self.check_arg(&reference.expr, expected, line),
            // `vec![a, b]`: the body is `a, b` — source-parsed macros strip
            // the delimiters, a replayed one keeps them as a leading group.
            Expr::Macro(macro_expr) if macro_expr.mac.path.is_ident("vec") => {
                let body = macro_expr.mac.tokens.clone();
                let body = match body.clone().into_iter().next() {
                    Some(proc_macro2::TokenTree::Group(group))
                        if group.delimiter() == proc_macro2::Delimiter::Bracket =>
                    {
                        group.stream()
                    },
                    _ => body,
                };
                for item in comma_separated(body) {
                    self.check_arg(&item, expected, line);
                }
            },
            Expr::Cast(cast) => {
                if let (Some(expected), Some(actual)) = (expected, integer_type(&cast.ty))
                    && actual != expected
                {
                    self.note(
                        arg,
                        &format!("cast to {actual} but the column is {expected}"),
                        line,
                    );
                }
            },
            _ => {},
        }
    }
}

impl<'ast> Visit<'ast> for Offences {
    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if COMPARISONS.contains(&call.method.to_string().as_str()) {
            let mut columns = Columns::default();
            columns.visit_expr(&call.receiver);
            if !columns.variants.is_empty() {
                let expected = self.expected(&columns.variants);
                let line = self.call_line(&columns.variants[0], &call.method);
                for arg in &call.args {
                    self.check_arg(arg, expected.as_deref(), line);
                }
            }
        }
        visit::visit_expr_method_call(self, call);
    }
}

/// Offences in one source file.
fn offences_in(source: &str, column_types: &BTreeMap<String, BTreeSet<String>>) -> Vec<String> {
    let parsed = syn::parse_file(source).expect("source must parse");
    let mut checker = Offences {
        column_types: column_types.clone(),
        file: "<snippet>".into(),
        source: source.to_string(),
        ..Default::default()
    };
    checker.visit_file(&parsed);
    checker.found
}

const REJECTED: &[(&str, &str)] = &[
    (
        "icon_type_model::Column::ParentId.eq(-1)",
        "bare integer literal",
    ),
    ("Column::ParentId.ne(0)", "bare integer literal"),
    (
        "Column::ParentId.is_in(vec![-1, 2])",
        "bare integer literal",
    ),
    ("Column::Version.between(1, 2)", "bare integer literal"),
    (
        "Column::ParentId.eq(-1i32)",
        "bound as i32 but the column is i64",
    ),
    (
        "Column::ParentId.eq(1 as i32)",
        "cast to i32 but the column is i64",
    ),
    ("Column::Status.ne(0)", "bare integer literal"),
    (
        "Expr::col(Column::SpecialFlag).bit_and(mask).ne(0)",
        "bare integer literal",
    ),
    (
        "Column::Version.into_expr().add(1).eq(2i32)",
        "bound as i32 but the column is i64",
    ),
];

const ACCEPTED: &[&str] = &[
    "icon_type_model::Column::ParentId.eq(-1i64)",
    "Column::ParentId.eq(parent_id)",
    "Column::ParentId.is_in(&parents)",
    "Column::ParentId.is_in(vec![root, parent])",
    "Column::Version.between(1i64, last_version)",
    "Column::Status.ne(0i32)",
    "Column::SpecialFlag.eq(0i32)",
    "Column::DelFlag.eq(false)",
    "Column::Name.like(format!(\"%{name}%\"))",
    "Column::ParentId.eq(payload.parent_id.unwrap_or(-1i64))",
    "type_list.contains(&-1)",
    "Expr::col(Column::SpecialFlag).bit_and(mask).ne(0i32)",
    "Expr::col(Column::Version).add(1i64).eq(last)",
    "other.eq(0)",
    "count.ne(1)",
];

/// The guard itself must recognise every rejected shape and let the accepted
/// ones through — otherwise the workspace scan below could be vacuous.
#[test]
fn the_guard_tells_widths_apart() {
    let column_types = column_types(&workspace_root());
    let widths = |column: &str| {
        column_types
            .get(column)
            .map(|set| set.iter().cloned().collect::<Vec<_>>())
    };
    assert_eq!(widths("parent_id"), Some(vec!["i64".to_string()]));
    assert_eq!(widths("status"), Some(vec!["i32".to_string()]));

    for (snippet, reason) in REJECTED {
        let found = offences_in(&format!("fn f() {{\n    {snippet};\n}}"), &column_types);
        assert!(
            found.iter().any(|offence| offence.contains(reason)),
            "{snippet} must be rejected for `{reason}`, got {found:?}"
        );
        assert!(
            found.iter().all(|offence| offence.contains("<snippet>:2:")),
            "{snippet}: offences must carry the source line, got {found:?}"
        );
    }
    for snippet in ACCEPTED {
        let found = offences_in(&format!("fn f() {{\n    {snippet};\n}}"), &column_types);
        assert!(
            found.is_empty(),
            "{snippet} must be accepted, got {found:?}"
        );
    }
}

#[test]
fn column_comparisons_state_the_column_width() {
    let root = workspace_root();
    let column_types = column_types(&root);
    assert!(
        !column_types.is_empty(),
        "entity models must be discoverable"
    );

    let mut files = Vec::new();
    rust_files(&root.join("packages"), &mut files);
    rust_files(&root.join("tests/rust"), &mut files);
    assert!(files.len() > 20, "workspace sources must be discoverable");

    let mut offences = Vec::new();
    for file in &files {
        let source = std::fs::read_to_string(file)
            .unwrap_or_else(|err| panic!("read {}: {err}", file.display()));
        let relative = file
            .strip_prefix(&root)
            .unwrap_or(file)
            .display()
            .to_string();
        let parsed =
            syn::parse_file(&source).unwrap_or_else(|err| panic!("parse {relative}: {err}"));
        let mut checker = Offences {
            column_types: column_types.clone(),
            file: relative,
            source,
            ..Default::default()
        };
        checker.visit_file(&parsed);
        offences.append(&mut checker.found);
    }
    assert!(
        offences.is_empty(),
        "an integer compared with a column must carry the column's width: \
         sqlx caches prepared statements by SQL text and never re-checks the \
         bound types, so two call sites behind the same SQL text with \
         different widths fail each other on one connection\n{}",
        offences.join("\n")
    );
}
