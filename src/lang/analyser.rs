/*
 * Copyright (c) 2026 Emilie Bang Holmberg (github.com/EmmiPigen).
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU General Public License as published by
 * the Free Software Foundation, either version 3 of the License.
 *
 * This project utilizes the 'trustworthiness-checker' crate, which is
 * property of the INTO-CPS Association and used under the ICAPL (GPL Mode).
 */

use std::{cmp::Reverse, str::FromStr};

use crate::{
    lang::{
        docs::DocComments,
        syntax::lexer::{Token, tokenize},
    },
    utils::byte_to_pos,
};
use regex::Regex;
use ropey::Rope;
use tower_lsp_server::ls_types::*;
use trustworthiness_checker::lang::dsrv::{
    DsrvParseError, LanguageError,
    ast::{
        CheckedDsrvSpecification, Declaration, DsrvAstError, DsrvSpecification, ExprRef, ExprView,
    },
    diagnostics::{SemanticError, SemanticWarning},
    modules::{ImportError, ModuleCollectError},
    parser::parse_str,
    span::Span,
};

/// A source symbol whose span is not exposed by the checker AST.
///
/// The checker owns expression spans. Declaration and assignment-LHS spans are
/// parser-local.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SymbolSpan {
    pub name: String,
    pub span: Span,
    pub name_span: Span,     // span of the declaration name only ("in x" -> 3..4)
    pub role: SymbolRole,    // declaration (in, out, aux) or equation
    pub doc: Option<String>, // documentation
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SymbolRole {
    Declaration,
    Equation,
    TypeAlias,
    Function,
    Constant,
}

#[derive(Clone, Debug)]
pub struct Analysis {
    /// The checker-owned parsed specification. Expression cursors are created
    /// from this owner only for the duration of an LSP request.
    pub spec: Option<DsrvSpecification>,
    /// Keep the real checked specification so type-check status is represented
    /// by checker data rather than a local marker type.
    pub typed: Option<CheckedDsrvSpecification>,
    pub diags: Vec<Diagnostic>,
    pub symbol_spans: Vec<SymbolSpan>,
}

impl Analysis {
    /// Synchronous core of the analysis pipeline.
    pub fn analyze_sync(text: &str) -> Analysis {
        Self::analyse_specification_inner(text)
    }

    pub async fn analyse_specification(text: &str) -> Analysis {
        Self::analyse_specification_inner(text)
    }

    pub async fn analyze_specification(text: &str) -> Analysis {
        Self::analyse_specification_inner(text)
    }

    fn analyse_specification_inner(text: &str) -> Analysis {
        let lexer_symbol_spans = Self::symbol_spans(text);

        let doc_diags = Self::doc_diags(text);

        let spec = match parse_str(text) {
            Ok(spec) => spec,
            Err(error) => {
                log::error!("Parsing error: {error:?}");
                return Analysis {
                    spec: None,
                    typed: None,
                    diags: [vec![Self::parse_diag(text, error)], doc_diags].concat(),
                    symbol_spans: lexer_symbol_spans,
                };
            }
        };

        let symbol_spans = Self::ast_symbol_spans(&spec, &lexer_symbol_spans);

        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            match spec.clone().validate() {
                Err(errors) => (Err(errors), Vec::new()),
                Ok(validated) => validated.check().into_parts(),
            }
        }));

        match outcome {
            Ok((Ok(typed), warnings)) => Analysis {
                spec: Some(spec),
                typed: Some(typed),
                diags: [Self::warning_diags(text, &warnings), doc_diags].concat(),
                symbol_spans,
            },
            Ok((Err(errors), warnings)) => {
                let rope = Rope::from_str(text);
                let mut diags: Vec<Diagnostic> = errors
                    .iter()
                    .map(|error| Self::create_semantic_diag(&rope, error))
                    .collect();
                diags.extend(
                    warnings
                        .iter()
                        .map(|warning| Self::create_warning_diag(&rope, warning)),
                );
                diags.extend(doc_diags);
                Analysis {
                    spec: Some(spec),
                    typed: None,
                    diags,
                    symbol_spans,
                }
            }
            Err(panic_payload) => {
                // Parsing succeeded, so retain the raw owner and let editor
                // requests continue to use its syntax.
                eprintln!(
                    "[dsrv-lsp] type_check panicked (unimplemented feature?): {:?}",
                    panic_payload
                );
                Analysis {
                    spec: Some(spec),
                    typed: None,
                    diags: doc_diags,
                    symbol_spans,
                }
            }
        }
    }

    fn ast_symbol_spans(
        spec: &DsrvSpecification,
        lexer_symbol_spans: &[SymbolSpan],
    ) -> Vec<SymbolSpan> {
        let mut symbol_spans: Vec<SymbolSpan> = spec
            .declarations()
            .iter()
            // declarations() includes type aliases, which name a type rather than a
            // stream and so have no entry here.
            .filter_map(|entry| {
                let symbol_name = match entry {
                    Declaration::TypeAlias { name, .. } => name.as_str().to_owned(),
                    _ => entry.stream()?.name(),
                };
                let lexer = lexer_symbol_spans.iter().find(|symbol| {
                    symbol.name == symbol_name
                        && entry.span().contains_offset(symbol.span.start)
                        && entry.span().contains_offset(symbol.span.end)
                });
                let (span, role) = match entry {
                    Declaration::Equation { .. } => (
                        lexer.map_or_else(|| entry.span(), |symbol| symbol.span),
                        SymbolRole::Equation,
                    ),
                    Declaration::TypeAlias { .. } => (entry.span(), SymbolRole::TypeAlias),
                    Declaration::Input { .. }
                    | Declaration::Output { .. }
                    | Declaration::Aux { .. } => (entry.span(), SymbolRole::Declaration),
                };
                let name_span = lexer.map_or_else(|| entry.span(), |symbol| symbol.name_span);
                let doc = lexer.and_then(|symbol| symbol.doc.clone());
                Some(SymbolSpan {
                    name: symbol_name,
                    span,
                    name_span,
                    role,
                    doc,
                })
            })
            .collect();

        symbol_spans.extend(
            lexer_symbol_spans
                .iter()
                .filter(|symbol| {
                    symbol.role == SymbolRole::Function || symbol.role == SymbolRole::Constant
                })
                .cloned(),
        );

        symbol_spans.sort_by_key(|symbol| (symbol.span.start, Reverse(symbol.span.end)));

        symbol_spans
    }

    fn symbol_spans(source: &str) -> Vec<SymbolSpan> {
        let tokens = tokenize(source);
        let docs = DocComments::extract(source);
        let mut symbols = Vec::new();

        for (index, token) in tokens.iter().enumerate() {
            let keyword_role = match token.token {
                Token::In | Token::Out | Token::Aux | Token::Var => Some(SymbolRole::Declaration),
                Token::Type => Some(SymbolRole::TypeAlias),
                Token::Def => Some(SymbolRole::Function),
                Token::Const => Some(SymbolRole::Constant),
                _ => None,
            };

            if let Some(role) = keyword_role {
                if let Some(name) = tokens
                    .get(index + 1)
                    .filter(|next| next.token == Token::Identifier)
                {
                    let end = match role {
                        SymbolRole::Function => tokens[index + 1..]
                            .iter()
                            .position(|next| next.token == Token::Eq)
                            .map(|offset| tokens[index + offset].span.end)
                            .unwrap_or(name.span.end),
                        SymbolRole::Constant => tokens[index + 1..]
                            .iter()
                            .find(|next| next.token == Token::Eq)
                            .map(|eq| {
                                let rest = &source[eq.span.end..];
                                let line = &rest[..rest.find('\n').unwrap_or(rest.len())];
                                eq.span.end + line.trim_end().len()
                            })
                            .unwrap_or(name.span.end),

                        SymbolRole::Declaration | SymbolRole::Equation | SymbolRole::TypeAlias => {
                            name.span.end
                        }
                    };
                    symbols.push(SymbolSpan {
                        name: name.content.clone(),
                        span: Span {
                            start: token.span.start as u32,
                            end: end as u32,
                        },
                        name_span: Span {
                            start: name.span.start as u32,
                            end: name.span.end as u32,
                        },
                        role,
                        doc: docs.for_item_at(source, token.span.start),
                    });
                }
            } else if token.token == Token::Identifier
                && tokens
                    .get(index + 1)
                    .is_some_and(|next| next.token == Token::Eq)
                && index
                    .checked_sub(1)
                    .and_then(|previous| tokens.get(previous))
                    .is_none_or(|previous| {
                        previous.token != Token::Type
                            && previous.token != Token::Arrow
                            && previous.token != Token::Colon
                    })
            {
                let span = Span {
                    start: token.span.start as u32,
                    end: token.span.end as u32,
                };
                symbols.push(SymbolSpan {
                    name: token.content.clone(),
                    span,
                    name_span: span,
                    role: SymbolRole::Equation,
                    doc: docs.for_item_at(source, token.span.start),
                });
            }
        }

        symbols.sort_by_key(|symbol| (symbol.span.start, Reverse(symbol.span.end)));
        symbols
    }

    /// Return the smallest checker-owned expression span containing `offset`.
    /// The inclusive boundary behavior matches [`Span::contains_offset`].
    pub fn node_at_offset(&self, offset: u32) -> Option<ExprRef<'_>> {
        self.spec
            .as_ref()?
            .nodes()
            .filter(|node| node.span().contains_offset(offset))
            .min_by_key(|node| node.span().len())
    }

    pub fn symbol_at_offset(&self, offset: u32) -> Option<&SymbolSpan> {
        self.symbol_spans
            .iter()
            .filter(|symbol| symbol.span.contains_offset(offset))
            .min_by_key(|symbol| symbol.span.len())
    }

    pub fn is_lambda_bound(&self, name: &str, offset: u32) -> bool {
        let Some(spec) = self.spec.as_ref() else {
            return false;
        };

        spec.nodes().any(|node| {
            node.span().contains_offset(offset)
                && matches!(
                    node.view(),
                    ExprView::Lambda(parameters, _)
                        if parameters
                            .iter()
                            .any(|(parameter, _)| parameter.name() == name)
                )
        })
    }

    pub fn reference_at_offset(&self, pos_offset: u32) -> Option<(String, Option<SymbolRole>)> {
        let (name, role) = self
            .symbol_at_offset(pos_offset)
            .map(|symbol| (symbol.name.clone(), Some(symbol.role)))
            .or_else(|| match self.node_at_offset(pos_offset)?.view() {
                ExprView::Var(variable)
                | ExprView::SIndex(variable, _)
                | ExprView::MonitoredAt(variable, _) => Some((variable.name(), None)),
                _ => None,
            })?;

        if self.is_lambda_bound(&name, pos_offset) {
            return None;
        }

        Some((name, role))
    }

    pub fn symbol_named(&self, name: &str, role: Option<SymbolRole>) -> Option<&SymbolSpan> {
        self.symbol_spans
            .iter()
            .find(|symbol| symbol.name == name && role.is_none_or(|wanted| symbol.role == wanted))
    }

    fn semantic_error_message(error: &SemanticError) -> String {
        match error {
            SemanticError::DuplicateDeclaration { variable, .. } => {
                format!("Duplicate declaration: `{}`", variable.name())
            }
            SemanticError::TypeError(error) => format!("Type error: {}", error.message()),
            SemanticError::DeferredError(message, ..) => format!("Deferred error: {message}"),
            SemanticError::UndeclaredVariable(message, ..) => {
                format!("Undeclared variable: {message}")
            }
            SemanticError::MissingTypeAnnotation(message, ..) => {
                format!("Missing type annotation: {message}")
            }
            SemanticError::MissingTypeAscription(message, ..) => {
                format!("Missing type ascription: {message}")
            }
            SemanticError::UnsupportedLiteral(message, ..) => {
                format!("Unsupported literal: {message}")
            }
            SemanticError::UnsupportedExpression(message, ..) => {
                format!("Unsupported expression: {message}")
            }
            SemanticError::InvalidRuntimeScope(message, ..) => {
                format!("Invalid runtime scope: {message}")
            }
            SemanticError::UnresolvedType(error) => {
                format!("Unresolved type: {}", error.message())
            }
        }
    }

    fn parse_diag(text: &str, error: DsrvParseError) -> Diagnostic {
        let details = format!("{error:?}\n{error}");
        let position = Self::parse_error_position(&details);
        let (message, end) = if details.contains("UnrecognizedEof")
            || details.contains("Unrecognized EOF")
        {
            ("Syntax error: Unexpected EOF", position)
        } else if details.contains("InvalidToken") {
            ("Syntax error: Invalid Token", position)
        } else if details.contains("Unrecognized token") {
            // The current LALR parser reports invalid characters as an
            // unrecognized token. Preserve the old, more useful diagnostic
            // for characters that cannot be part of DSRV syntax.
            if Self::source_char_at(text, position) == Some('\\') {
                ("Syntax error: Invalid Token", position)
            } else {
                (
                    "Syntax error: Unrecognized token",
                    Position::new(position.line, position.character.saturating_add(1)),
                )
            }
        } else if details.contains("ExtraToken") {
            (
                "Syntax error: Extra token:",
                Position::new(position.line, position.character.saturating_add(1)),
            )
        } else if details.contains("UnrecognizedToken") {
            (
                "Syntax error: Unrecognized token",
                Position::new(position.line, position.character.saturating_add(1)),
            )
        } else {
            let (mut message, span) = match &error {
                DsrvParseError::Ast(e) => (format!("Syntax error: {e}"), Self::ast_error_span(e)),
                DsrvParseError::Language(e) => {
                    (format!("Language error: {e}"), Self::language_error_span(e))
                }
                DsrvParseError::Import(e) => {
                    (format!("Module error: {e}"), Self::import_error_span(e))
                }
                DsrvParseError::Collect(e) => {
                    (format!("Module error: {e}"), Self::collect_error_span(e))
                }
                DsrvParseError::Modules(s) => (format!("Module error: {s}"), None),
                DsrvParseError::Resolve(e) => (format!("Name error: {e}"), None),
                DsrvParseError::Transcode(e) => (format!("Internal error: {e}"), None),
                DsrvParseError::Provenance(e) => (format!("Internal error: {e}"), None),
                DsrvParseError::Syntax(_) => ("Syntax error: Invalid DSRV syntax".to_owned(), None),
            };
            let range = span
                .map(|span| Self::span_range(text, span))
                .unwrap_or_else(|| Range::new(position, position));

            if let Some(span) = span {
                message = message.replace(&format!(" at {span:?}"), "");
            }
            return Self::create_diag(&message, range, DiagnosticSeverity::ERROR);
        };

        Self::create_diag(
            message,
            Range::new(position, end),
            DiagnosticSeverity::ERROR,
        )
    }

    fn source_char_at(text: &str, position: Position) -> Option<char> {
        text.lines()
            .nth(position.line as usize)
            .and_then(|line| line.as_bytes().get(position.character as usize))
            .map(|byte| *byte as char)
    }

    fn parse_error_position(details: &str) -> Position {
        let pattern = Regex::new(r"line\s+(\d+),\s*column\s+(\d+)")
            .expect("parse error location regex is valid");
        let Some(captures) = pattern.captures(details) else {
            return Position::new(0, 0);
        };
        let line = captures
            .get(1)
            .and_then(|value| value.as_str().parse::<u32>().ok())
            .unwrap_or(1)
            .saturating_sub(1);
        let character = captures
            .get(2)
            .and_then(|value| value.as_str().parse::<u32>().ok())
            .unwrap_or(1)
            .saturating_sub(1);
        Position::new(line, character)
    }

    fn ast_error_span(error: &DsrvAstError) -> Option<Span> {
        match error {
            DsrvAstError::DuplicateEquation { duplicate, .. } => Some(*duplicate),
            DsrvAstError::DuplicateExpressionField { .. }
            | DsrvAstError::InvalidExpressionForest(_)
            | DsrvAstError::InvalidExpressionMap(_) => None,
        }
    }

    fn language_error_span(error: &LanguageError) -> Option<Span> {
        match error {
            LanguageError::UnknownDialect { span, .. }
            | LanguageError::UnknownFeature { span, .. }
            | LanguageError::DuplicateHeader { span, .. }
            | LanguageError::HeaderAfterDeclaration { span, .. }
            | LanguageError::ExperimentsInCore { span }
            | LanguageError::NotCore { span, .. }
            | LanguageError::NeedsDistributed { span, .. }
            | LanguageError::CapitalisedName { span, .. }
            | LanguageError::NeedsExperiment { span, .. } => Some(*span),
            LanguageError::RequestConflict { .. } => None,
        }
    }

    fn import_error_span(error: &ImportError) -> Option<Span> {
        match error {
            ImportError::NoModule { span, .. }
            | ImportError::TooDeep { span, .. }
            | ImportError::MisplacedSelf { span } => Some(*span),
        }
    }

    fn collect_error_span(error: &ModuleCollectError) -> Option<Span> {
        match error {
            ModuleCollectError::ReservedModule { span, .. }
            | ModuleCollectError::UnknownEmbeddedModule { span, .. }
            | ModuleCollectError::EmbeddedImportOutsideCatalogue { span, .. }
            | ModuleCollectError::EmbeddedModuleDeclaration { span, .. } => Some(*span),
            ModuleCollectError::DuplicateModule { .. }
            | ModuleCollectError::MissingModule { .. } => None,
            ModuleCollectError::Syntax { .. } => None,
        }
    }

    fn span_range(text: &str, span: Span) -> Range {
        let rope = Rope::from_str(text);
        Range::new(
            byte_to_pos(&rope, span.start as usize).unwrap_or_default(),
            byte_to_pos(&rope, span.end as usize).unwrap_or_default(),
        )
    }

    fn create_diag(msg: &str, range: Range, severity: DiagnosticSeverity) -> Diagnostic {
        Diagnostic {
            range,
            severity: Some(severity),
            source: Some("DSRV".into()),
            message: msg.into(),
            ..Default::default()
        }
    }

    fn warning_diags(text: &str, warnings: &[SemanticWarning]) -> Vec<Diagnostic> {
        if warnings.is_empty() {
            return Vec::new();
        }
        let rope = Rope::from_str(text);
        warnings
            .iter()
            .map(|warning| Self::create_warning_diag(&rope, warning))
            .collect()
    }

    fn create_warning_diag(rope: &Rope, warning: &SemanticWarning) -> Diagnostic {
        let range = warning
            .span()
            .map(|span| Range {
                start: byte_to_pos(rope, span.start as usize).unwrap_or_default(),
                end: byte_to_pos(rope, span.end as usize).unwrap_or_default(),
            })
            .unwrap_or_default();
        let mut diagnostic =
            Self::create_diag(warning.message(), range, DiagnosticSeverity::WARNING);
        diagnostic.code = Some(NumberOrString::String(warning.code().to_string()));
        diagnostic
    }

    fn doc_diags(text: &str) -> Vec<Diagnostic> {
        DocComments::extract(text)
            .unattached(text)
            .into_iter()
            .map(|span| {
                let mut diagnostic = Self::create_diag(
                    "This doc comment documents nothing. A doc comment attaches to the \
                         item on the line immediately below it; a blank line or an ordinary \
                         `//` comment in between detaches it.",
                    Self::span_range(text, span),
                    DiagnosticSeverity::INFORMATION,
                );
                diagnostic.code = Some(NumberOrString::String("unattached-doc".to_owned()));
                diagnostic
            })
            .collect()
    }

    fn create_semantic_diag(rope: &Rope, error: &SemanticError) -> Diagnostic {
        let range = error
            .span()
            .map(|span| Range {
                start: byte_to_pos(rope, span.start as usize).unwrap_or_default(),
                end: byte_to_pos(rope, span.end as usize).unwrap_or_default(),
            })
            .unwrap_or_default();
        let mut diagnostic = Self::create_diag(
            &Self::semantic_error_message(error),
            range,
            DiagnosticSeverity::ERROR,
        );
        if let SemanticError::DuplicateDeclaration {
            variable, first, ..
        } = error
        {
            diagnostic.related_information = Some(vec![DiagnosticRelatedInformation {
                location: Location {
                    // `Backend::change` replaces this placeholder with the
                    // document URI before publishing the diagnostic.
                    uri: Uri::from_str("file:///").expect("placeholder URI is valid"),
                    range: Range {
                        start: byte_to_pos(rope, first.start as usize).unwrap_or_default(),
                        end: byte_to_pos(rope, first.end as usize).unwrap_or_default(),
                    },
                },
                message: format!("First declaration of `{}`", variable.name()),
            }]);
        }
        diagnostic
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::fixtures;
    use macro_rules_attribute::apply;
    use trustworthiness_checker::{async_test, lang::dsrv::ast::ExprView};

    #[apply(async_test)]
    async fn test_analyse_missing_annotations_is_rejected() {
        let analysis = fixtures::analyse_spec(fixtures::input_missing_annotations_simple()).await;
        assert!(!analysis.diags.is_empty());
        assert!(analysis.spec.is_some());
        assert!(analysis.typed.is_none());
    }

    #[apply(async_test)]
    async fn test_analyse_syntax_valid_input_typed() {
        let analysis = fixtures::analyse_spec(fixtures::input_typed_valid_simple()).await;
        assert!(
            analysis.diags.is_empty(),
            "unexpected diagnostics: {analysis:?}"
        );
        assert_eq!(analysis.spec.as_ref().unwrap().type_annotations().len(), 3);
        assert!(analysis.typed.is_some());
    }

    #[apply(async_test)]
    async fn test_analyse_empty_input() {
        let analysis = fixtures::analyse_spec(fixtures::input_empty()).await;
        let spec = analysis.spec.as_ref().unwrap();
        assert!(spec.input_vars().is_empty());
        assert!(spec.output_vars().is_empty());
        assert!(spec.aux_vars().is_empty());
        assert!(spec.type_annotations().is_empty());
        assert!(spec.nodes().next().is_none());
    }

    #[apply(async_test)]
    async fn test_analyse_syntax_invalid_input() {
        let analysis = fixtures::analyse_spec(fixtures::input_untyped_invalid_simple()).await;
        assert!(!analysis.diags.is_empty());
        assert!(analysis.spec.is_none());
    }

    #[apply(async_test)]
    async fn test_analyse_unformatted_input() {
        let analysis =
            fixtures::analyse_spec(fixtures::input_unformatted_missing_annotations()).await;
        assert!(analysis.spec.is_some());
        assert!(analysis.typed.is_none());
        assert!(!analysis.diags.is_empty());
    }

    #[apply(async_test)]
    async fn test_very_long_input() {
        let analysis = fixtures::analyse_spec(fixtures::input_long()).await;
        assert!(
            analysis.diags.is_empty(),
            "unexpected diagnostics: {analysis:?}"
        );
        assert!(analysis.spec.is_some());
    }

    #[apply(async_test)]
    async fn test_analyse_syntax_error_invalid_token() {
        let analysis = fixtures::analyse_spec(fixtures::input_parseError_invalid_token()).await;
        assert!(!analysis.diags.is_empty());
        assert_eq!(analysis.diags[0].message, "Syntax error: Invalid Token");
        assert_eq!(
            analysis.diags[0].range,
            Range::new(Position::new(4, 7), Position::new(4, 7))
        );
    }

    #[apply(async_test)]
    async fn test_analyse_syntax_error_unrecognized_eof() {
        let analysis = fixtures::analyse_spec(fixtures::input_parseError_unrecognizedEOF()).await;
        assert!(!analysis.diags.is_empty());
        assert_eq!(analysis.diags[0].message, "Syntax error: Unexpected EOF");
    }

    #[apply(async_test)]
    async fn test_analyse_syntax_error_unrecognized_token() {
        let analysis =
            fixtures::analyse_spec(fixtures::input_parseError_unrecognized_token()).await;
        assert!(!analysis.diags.is_empty());
        assert_eq!(
            analysis.diags[0].message,
            "Syntax error: Unrecognized token"
        );
    }

    #[test]
    fn a_language_error_names_the_missing_header_and_underlines_its_construct() {
        let analysis = Analysis::analyze_sync(fixtures::input_def_without_header());

        assert_eq!(analysis.diags.len(), 1, "{:?}", analysis.diags);
        assert_eq!(
            analysis.diags[0].message,
            "Language error: a function needs `use experimental::functions`"
        );
        assert_eq!(
            analysis.diags[0].range,
            Range::new(Position::new(0, 0), Position::new(0, 33))
        );
    }

    #[apply(async_test)]
    async fn test_analyse_type_error() {
        let analysis = fixtures::analyse_spec(fixtures::input_typed_invalid_simple()).await;
        assert!(!analysis.diags.is_empty());
        assert!(analysis.typed.is_none());
    }

    #[apply(async_test)]
    async fn test_analyse_semantic_undeclared_variable() {
        let analysis = fixtures::analyse_spec(fixtures::input_semantic_undeclared_var()).await;
        assert!(!analysis.diags.is_empty());
        assert!(analysis.diags[0].message.contains("Undeclared variable:"));
    }

    #[apply(async_test)]
    async fn test_analyse_semantic_type_error() {
        let analysis = fixtures::analyse_spec(fixtures::input_semantic_type_error()).await;
        assert!(!analysis.diags.is_empty());
        assert!(analysis.diags[0].message.contains("Type error:"));
    }

    #[test]
    fn duplicate_declaration_uses_duplicate_as_primary_and_first_as_related() {
        let source = "in x\nin x\nout y\ny = x";
        let analysis = Analysis::analyze_sync(source);

        assert!(analysis.spec.is_some());
        assert!(analysis.typed.is_none());
        let diagnostic = analysis
            .diags
            .iter()
            .find(|diagnostic| diagnostic.message.contains("Duplicate declaration"))
            .expect("duplicate declaration diagnostic");
        assert_eq!(
            diagnostic.range,
            Range::new(Position::new(1, 0), Position::new(1, 4))
        );
        let related = diagnostic
            .related_information
            .as_ref()
            .and_then(|information| information.first())
            .expect("first declaration related information");
        assert_eq!(
            related.location.range,
            Range::new(Position::new(0, 0), Position::new(0, 4))
        );
    }

    #[test]
    fn every_duplicate_points_to_the_original_declaration() {
        let source = "in x\nin x\nin x\nout y\ny = x";
        let analysis = Analysis::analyze_sync(source);
        let duplicate_diagnostics = analysis
            .diags
            .iter()
            .filter(|diagnostic| diagnostic.message.contains("Duplicate declaration"))
            .collect::<Vec<_>>();

        assert_eq!(duplicate_diagnostics.len(), 2);
        assert_eq!(
            duplicate_diagnostics[0].range,
            Range::new(Position::new(1, 0), Position::new(1, 4))
        );
        assert_eq!(
            duplicate_diagnostics[1].range,
            Range::new(Position::new(2, 0), Position::new(2, 4))
        );
        for diagnostic in duplicate_diagnostics {
            let related = diagnostic
                .related_information
                .as_ref()
                .and_then(|information| information.first())
                .expect("original declaration related information");
            assert_eq!(
                related.location.range,
                Range::new(Position::new(0, 0), Position::new(0, 4))
            );
        }
    }

    #[test]
    fn equation_only_stream_takes_its_type_from_its_expression() {
        let analysis = Analysis::analyze_sync("x = 1");

        assert!(analysis.diags.is_empty(), "{:?}", analysis.diags);
        let typed = analysis.typed.expect("checked equation-only stream");
        assert_eq!(
            typed.type_annotation(&"x".into()).map(ToString::to_string),
            Some("Int".to_owned())
        );
    }

    #[test]
    fn cross_role_declaration_is_rejected_but_retains_raw_ast() {
        let analysis = Analysis::analyze_sync("in shared\nout shared\nshared = 1");

        assert!(analysis.spec.is_some());
        assert!(analysis.typed.is_none());
        assert!(
            analysis
                .diags
                .iter()
                .any(|diagnostic| diagnostic.message.contains("Duplicate declaration"))
        );
    }

    #[test]
    fn test_parse_new_upstream_expression_forms() {
        for source in [
            "out z\nz = -1",
            "out z\nz = Tuple(1, 2)",
            "out z\nz = {value: 1}",
            r#"out z
z = Struct("value": 1).value"#,
        ] {
            let analysis = Analysis::analyze_sync(source);
            assert!(
                analysis.diags.is_empty(),
                "failed to parse {source:?}: {analysis:?}"
            );
            assert!(analysis.spec.is_some());
        }
    }

    #[test]
    fn test_node_at_offset_uses_real_ast_and_inclusive_boundaries() {
        let source = "out z\nz = x + y";
        let analysis = Analysis::analyze_sync(source);
        assert!(analysis.spec.is_some());
        assert!(analysis.typed.is_none());
        assert!(!analysis.diags.is_empty());

        let x_start = source.find('x').unwrap() as u32;
        let x_end = x_start + 1;
        for offset in [x_start, x_end] {
            let node = analysis.node_at_offset(offset).unwrap();
            assert!(matches!(node.view(), ExprView::Var(name) if name.name() == "x"));
        }

        let y_start = source.find('y').unwrap() as u32;
        let node = analysis.node_at_offset(y_start).unwrap();
        assert!(matches!(node.view(), ExprView::Var(name) if name.name() == "y"));
    }

    #[test]
    fn test_lambdas_and_folds_example() {
        let source = r#"in samples: List<Int>
in bias: Int
out doubled: List<Int>
out positives: List<Int>
out sum: Int
out adjustedSum: Int
out allPositive: Bool

doubled = List.map(\x: Int -> x * 2, samples)
positives = List.filter(\x: Int -> x > 0, samples)
sum = List.fold(\acc: Int, x: Int -> acc + x, 0, samples)
adjustedSum = (\total: Int -> total + bias)(sum)
allPositive = List.fold(\acc: Bool, x: Int -> acc && (x > 0), true, samples)
"#;

        let analysis = Analysis::analyze_sync(source);
        assert!(
            analysis.diags.is_empty(),
            "unexpected diagnostics: {:#?}",
            analysis.diags
        );
        assert!(analysis.spec.is_some());
        assert!(analysis.typed.is_some());
    }

    #[apply(async_test)]
    async fn test_analyse_untyped_with_comments() {
        let analysis = fixtures::analyse_spec(fixtures::input_simple_with_comments()).await;
        assert!(
            analysis.diags.is_empty(),
            "unexpected diagnostics: {:?}",
            analysis.diags
        );
        let symbols = &analysis.symbol_spans;
        assert!(symbols.len() >= 3);
        assert!(symbols[2].span.start > symbols[1].span.end);
    }

    #[apply(async_test)]
    async fn test_analyse_untyped_complex() {
        let analysis = fixtures::analyse_spec(fixtures::input_complex_missing_annotations()).await;
        assert!(analysis.spec.is_some());
        assert!(analysis.typed.is_none());
        assert!(!analysis.diags.is_empty());
        assert!(analysis.spec.as_ref().unwrap().nodes().next().is_some());
    }

    #[test]
    fn a_documented_declaration_carries_its_doc_into_the_analysis() {
        let source = "/// The sensor reading.\nin x: Int\nout z: Int\nz = x + 1";
        let analysis = Analysis::analyze_sync(source);

        let find = |name: &str| {
            analysis
                .symbol_spans
                .iter()
                .find(|symbol| symbol.name == name)
                .unwrap_or_else(|| panic!("{name} is a symbol"))
        };

        assert_eq!(find("x").doc.as_deref(), Some("The sensor reading."));
        assert_eq!(find("z").doc, None);
    }

    #[test]
    fn a_doc_diagnostic_never_displaces_the_real_problem() {
        let source = "/// Documents nothing.\n\nin x: Int\nout z: Int\nz = x +";
        let analysis = Analysis::analyze_sync(source);

        assert!(analysis.diags.len() >= 2, "{:?}", analysis.diags);
        assert!(
            analysis.diags[0].message.starts_with("Syntax error"),
            "{:?}",
            analysis.diags
        );
    }

    #[test]
    fn an_unattached_doc_block_is_reported_once_as_information() {
        let source = "/// Documents nothing.\n\nin x: Int\nout z: Int\nz = x + 1";
        let analysis = Analysis::analyze_sync(source);

        let reported: Vec<&Diagnostic> = analysis
            .diags
            .iter()
            .filter(|d| d.code == Some(NumberOrString::String("unattached-doc".to_owned())))
            .collect();

        assert_eq!(reported.len(), 1, "{:?}", analysis.diags);
        assert_eq!(reported[0].severity, Some(DiagnosticSeverity::INFORMATION));
        assert_eq!(
            reported[0].range,
            Range::new(Position::new(0, 0), Position::new(0, 22))
        );
    }

    #[test]
    fn an_unattached_doc_block_is_reported_while_the_file_does_not_parse() {
        let source = "/// Documents nothing.\n\nin x: Int\nout z: Int\nz = x +";
        let analysis = Analysis::analyze_sync(source);

        assert!(analysis.spec.is_none());
        assert!(
            analysis
                .diags
                .iter()
                .any(|d| d.message.contains("documents nothing")),
            "{:?}",
            analysis.diags
        );
    }

    #[test]
    fn a_simple_type_alias_is_one_symbol_and_not_an_equation() {
        let symbols = Analysis::symbol_spans("type Foo = Int");

        assert_eq!(symbols.len(), 1, "{symbols:?}");
        assert_eq!(symbols[0].name, "Foo");
        assert_eq!(symbols[0].role, SymbolRole::TypeAlias);
    }

    #[test]
    fn a_generic_type_alias_is_one_symbol() {
        let symbols = Analysis::symbol_spans("type NestedList<X> = List<List<X>>");

        assert_eq!(symbols.len(), 1, "{symbols:?}");
        assert_eq!(symbols[0].name, "NestedList");
        assert_eq!(symbols[0].role, SymbolRole::TypeAlias);
    }

    #[test]
    fn a_type_alias_becomes_a_symbol_with_its_own_role() {
        let text = fixtures::input_type_alias_and_complex_types();
        let analysis = Analysis::analyze_sync(text);

        assert!(analysis.spec.is_some());

        assert!(
            analysis.typed.is_some(),
            "unexpected diagnostics: {:?}",
            analysis.diags
        );

        let alias = analysis
            .symbol_spans
            .iter()
            .find(|symbol| symbol.name == "NestedList")
            .expect("a type alias is a symbol");

        assert_eq!(alias.role, SymbolRole::TypeAlias);
    }

    #[test]
    fn a_def_is_one_symbol() {
        let symbols = Analysis::symbol_spans("def f(x: Int) -> Int = x + 1");

        assert_eq!(symbols.len(), 1, "{symbols:?}");
        assert_eq!(symbols[0].name, "f");
        assert_eq!(symbols[0].role, SymbolRole::Function);
    }

    #[test]
    fn a_def_symbol_covers_its_signature_but_not_its_body() {
        let text = "def f(x: Int) -> Int = x + 1";
        let symbols = Analysis::symbol_spans(text);

        let span = symbols[0].span;
        assert_eq!(
            &text[span.start as usize..span.end as usize],
            "def f(x: Int) -> Int"
        );

        let name_span = symbols[0].name_span;
        assert_eq!(&text[name_span.start as usize..name_span.end as usize], "f");
    }

    #[test]
    fn a_generic_def_is_one_symbol_and_its_return_type_is_not_an_equation() {
        // Without the `->` guard, `T = x` reads as an equation for `T`.
        let symbols = Analysis::symbol_spans("def id<T>(x: T) -> T = x");

        assert_eq!(symbols.len(), 1, "{symbols:?}");
        assert_eq!(symbols[0].name, "id");
        assert_eq!(symbols[0].role, SymbolRole::Function);
    }

    #[test]
    fn a_def_stays_a_symbol_when_the_spec_parses() {
        // `declarations()` has no defs, so they must be carried across from
        // the lexer pass or they vanish as soon as the file is valid.
        let analysis = Analysis::analyze_sync(fixtures::input_documented_def());

        assert!(analysis.spec.is_some(), "{:?}", analysis.diags);

        let def = analysis
            .symbol_spans
            .iter()
            .find(|symbol| symbol.name == "double")
            .expect("a def is a symbol");

        assert_eq!(def.role, SymbolRole::Function);
        assert_eq!(def.doc.as_deref(), Some("Doubles its input."));
    }

    #[test]
    fn a_const_symbol_covers_its_value_up_to_the_end_of_the_line() {
        let text = "const limit: Int = 3   \nin x: Int";
        let symbols = Analysis::symbol_spans(text);

        let constant = symbols
            .iter()
            .find(|symbol| symbol.name == "limit")
            .expect("a const is a symbol");

        assert_eq!(constant.role, SymbolRole::Constant);
        assert_eq!(
            &text[constant.span.start as usize..constant.span.end as usize],
            "const limit: Int = 3"
        );
    }

    #[test]
    fn a_const_stays_a_symbol_when_the_spec_parses() {
        let analysis = Analysis::analyze_sync(fixtures::input_documented_const());

        assert!(analysis.spec.is_some(), "{:?}", analysis.diags);

        let constant = analysis
            .symbol_spans
            .iter()
            .find(|symbol| symbol.name == "limit")
            .expect("a const is a symbol");

        assert_eq!(constant.role, SymbolRole::Constant);
    }

    #[test]
    fn a_type_after_a_colon_is_not_an_equation() {
        // Without the `:` guard, `Foo = 1` reads as an equation for `Foo`.
        let symbols = Analysis::symbol_spans("out x: Foo = 1\nconst y: Foo = 2");

        assert!(
            symbols.iter().all(|symbol| symbol.name != "Foo"),
            "{symbols:?}"
        );
    }
}
