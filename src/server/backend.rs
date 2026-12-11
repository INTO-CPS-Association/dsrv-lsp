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

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use crate::lang::analyser::Analysis;
use crate::lang::analyser::SymbolRole;
use crate::lang::analyser::SymbolSpan;
use crate::lang::syntax::completions_list::*;
use crate::lang::syntax::lexer::*;
use crate::utils::byte_to_pos;
use crate::utils::pos_to_offset;
use dashmap::DashMap;
use ropey::Rope;
use tower_lsp_server::ls_types::request::GotoDeclarationParams;
use tower_lsp_server::ls_types::request::GotoDeclarationResponse;
use tower_lsp_server::{Client, ls_types::*};
use trustworthiness_checker::Declaration;
use trustworthiness_checker::{
    VarName,
    lang::dsrv::{
        ast::{ExprView, SyntaxLiteral},
        span::Span,
    },
};

macro_rules! documentation {
    ($value:expr) => {
        Some(Documentation::MarkupContent(MarkupContent {
            kind: MarkupKind::Markdown,
            value: $value.to_string(),
        }))
    };
}
macro_rules! hover_doc {
    ($value:expr) => {
        HoverContents::Markup(MarkupContent {
            kind: MarkupKind::Markdown,
            value: $value.to_string(),
        })
    };
}

#[derive(Debug, Clone)]
pub struct Backend {
    pub client: Client,
    // Store the analysis, rope and lexed tokens for each document URI.
    document_map: DashMap<Uri, Rope>,
    analysis_map: DashMap<Uri, Arc<Analysis>>,
    token_map: DashMap<Uri, Vec<TokenData>>,
    revision_map: DashMap<Uri, u64>,
}

// Backend implementation for the language server
impl Backend {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            document_map: DashMap::new(),
            analysis_map: DashMap::new(),
            token_map: DashMap::new(),
            revision_map: DashMap::new(),
        }
    }
    pub async fn change(&self, uri: Uri, text: &str) {
        self.logger(format!("Analyzing document `{:?}`", uri), MessageType::INFO)
            .await;

        // Publish the current document and token state before doing the
        // potentially expensive parse/type-check. Invalidate the previous AST
        // immediately so requests cannot combine it with the new rope.
        let revision = {
            let mut entry = self.revision_map.entry(uri.clone()).or_insert(0);
            *entry = entry.saturating_add(1);
            *entry
        };
        self.document_map.insert(uri.clone(), Rope::from_str(text));
        self.token_map.insert(uri.clone(), tokenize(text));
        self.analysis_map.remove(&uri);

        // Run analysis on a dedicated blocking thread so the tokio runtime stays
        // responsive to hover, completion and other LSP requests while the
        // (potentially slow) parser and type-checker run. `analyze_sync` is a
        // plain synchronous function so it can be called directly from the
        // blocking thread pool without needing `block_on`.
        #[cfg(not(test))]
        let analysis = {
            use std::path::Path;

            let text_owned = text.to_string();
            let dir = uri
                .to_file_path()
                .and_then(|path| path.parent().map(Path::to_path_buf));
            tokio::task::spawn_blocking(move || Analysis::analyze_in(&text_owned, dir.as_deref()))
                .await
                .unwrap_or_else(|join_err| {
                    eprintln!("[dsrv-lsp] analysis task panicked: {:?}", join_err);
                    Analysis {
                        spec: None,
                        typed: None,
                        diags: vec![],
                        symbol_spans: vec![],
                    }
                })
        };

        #[cfg(test)]
        let analysis = Analysis::analyze_sync(text);
        // A newer didChange may have completed while this analysis was
        // running. Never overwrite its AST or diagnostics with an older result.
        if self
            .revision_map
            .get(&uri)
            .is_none_or(|current| *current != revision)
        {
            return;
        }

        let mut diags = analysis.diags.clone();
        for diagnostic in &mut diags {
            if let Some(related) = &mut diagnostic.related_information {
                for information in related {
                    information.location.uri = uri.clone();
                }
            }
        }

        self.analysis_map.insert(uri.clone(), Arc::new(analysis));

        self.client
            .publish_diagnostics(uri.clone(), diags, None)
            .await;
    }

    // function to provide completion items based on the current position in the document and the context of the code at that position.
    pub fn get_completion(&self, params: CompletionParams) -> Option<Vec<CompletionItem>> {
        let pos = params.text_document_position;
        let uri_key = pos.text_document.uri;

        let pos_offset = {
            let rope = self.document_map.get(&uri_key)?;
            pos_to_offset(pos.position, &rope).unwrap_or_default()
        };
        let context = {
            let tokens = self.token_map.get(&uri_key)?;
            filter_suggestions(pos_offset as usize, tokens.value())
        };

        let mut items = BUILTIN_REGISTRY
            .iter()
            .filter(|builtin| context.iter().any(|c| builtin.trigger_context.contains(c)))
            .map(create_item)
            .collect::<Vec<_>>();

        let analysis = Arc::clone(self.analysis_map.get(&uri_key)?.value());
        let variables = get_all_declared_symbols(&analysis);
        items.extend(
            variables
                .iter()
                .filter(|var| context.iter().any(|c| var.trigger_context.contains(c)))
                .map(|var| CompletionItem {
                    label: var.label.clone(),
                    kind: Some(var.kind),
                    detail: Some(match &var.type_anno {
                        Some(ty) => format!("{ty} · {}", var.detail),
                        None => var.detail.clone(),
                    }),
                    documentation: var.doc.as_ref().and_then(|doc| documentation!(doc)),
                    ..Default::default()
                }),
        );
        Some(items)
    }

    /// Provide hover information from the current owner and transient cursors.
    pub fn provide_hover(&self, params: HoverParams) -> Option<Hover> {
        let pos = params.text_document_position_params;
        let uri_key = pos.text_document.uri;
        let analysis = Arc::clone(self.analysis_map.get(&uri_key)?.value());
        let rope = self.document_map.get(&uri_key)?.clone();
        let pos_offset = pos_to_offset(pos.position, &rope).unwrap_or_default();

        // Declaration and assignment-LHS spans are parser-local. They are
        // checked before expression nodes so those editor behaviors remain
        // available without inventing another expression representation.
        if let Some(symbol) = analysis.symbol_at_offset(pos_offset) {
            return match symbol.role {
                SymbolRole::TypeAlias | SymbolRole::Function | SymbolRole::Constant => {
                    create_source_hover(symbol, symbol.span, &rope)
                }
                SymbolRole::Declaration | SymbolRole::Equation => {
                    let variable = VarName::new(&symbol.name);
                    return create_variable_hover(&analysis, &variable, symbol.span, &rope);
                }
            };
        }

        if let Some(tokens) = self.token_map.get(&uri_key)
            && let Some((symbol, span)) = use_site_symbol(&analysis, &tokens, pos_offset)
        {
            return create_source_hover(symbol, span, &rope);
        }

        let node = analysis.node_at_offset(pos_offset)?;
        let span = node.span();
        let label = match node.view() {
            ExprView::Var(variable)
            | ExprView::SIndex(variable, _)
            | ExprView::MonitoredAt(variable, _) => {
                return create_variable_hover(&analysis, variable, span, &rope);
            }
            ExprView::Val(SyntaxLiteral::Bool(value)) => {
                if *value {
                    "true"
                } else {
                    "false"
                }
            }
            ExprView::Dynamic(..) => "dynamic",
            ExprView::Defer(..) => "defer",
            ExprView::Update(..) => "update",
            ExprView::Default(..) => "default",
            ExprView::IsDefined(..) => "is_defined",
            ExprView::When(..) => "when",
            ExprView::Latch(..) => "latch",
            ExprView::Init(..) => "init",
            ExprView::If(..) => "If then else",
            ExprView::Dist(..) => "dist",
            ExprView::List(..) => "List.",
            ExprView::LIndex(..) => "List.get",
            ExprView::LAppend(..) => "List.append",
            ExprView::LConcat(..) => "List.concat",
            ExprView::LHead(..) => "List.head",
            ExprView::LTail(..) => "List.tail",
            ExprView::LLen(..) => "List.len",
            ExprView::LMap(..) => "List.map",
            ExprView::LFilter(..) => "List.filter",
            ExprView::LFold(..) => "List.fold",
            ExprView::Map(..) => "Map.",
            ExprView::MGet(..) => "Map.get",
            ExprView::MInsert(..) => "Map.insert",
            ExprView::MRemove(..) => "Map.remove",
            ExprView::MHasKey(..) => "Map.has_key",
            ExprView::Sin(..) => "sin",
            ExprView::Cos(..) => "cos",
            ExprView::Tan(..) => "tan",
            ExprView::Abs(..) => "abs",
            ExprView::Not(..) => "Not",
            ExprView::Neg(..) => "Neg",
            _ => return None,
        };

        let builtin = get_builtin_by_label(label)?;
        Some(create_hover_item(builtin, &span, &rope))
    }

    pub fn document_symbols(&self, params: DocumentSymbolParams) -> Option<DocumentSymbolResponse> {
        let uri_key = params.text_document.uri;
        let analysis = Arc::clone(self.analysis_map.get(&uri_key)?.value());
        let rope = self.document_map.get(&uri_key)?.clone();
        let spec = analysis.spec.as_ref()?;

        let mut declared: HashSet<String> = HashSet::new();
        let mut equations: HashMap<String, &Declaration> = HashMap::new();

        for decl in spec.declarations() {
            match decl {
                Declaration::Input { name, .. }
                | Declaration::Output { name, .. }
                | Declaration::Aux { name, .. } => {
                    declared.insert(name.name());
                }
                Declaration::Equation { name, .. } => {
                    equations.insert(name.name(), decl);
                }
                Declaration::TypeAlias { .. } => {}
            }
        }

        let mut result: Vec<DocumentSymbol> = Vec::new();

        for decl in spec.declarations() {
            if let Declaration::Equation { name, .. } = decl {
                if declared.contains(&name.name()) {
                    continue;
                }
            }

            let children = match decl {
                Declaration::Input { name, .. }
                | Declaration::Output { name, .. }
                | Declaration::Aux { name, .. } => equations
                    .get(&name.name())
                    .copied()
                    .map(|equation| vec![create_document_symbol(&analysis, &rope, equation, None)]),
                Declaration::Equation { .. } | Declaration::TypeAlias { .. } => None,
            };

            result.push(create_document_symbol(&analysis, &rope, decl, children));
        }

        Some(DocumentSymbolResponse::Nested(result))
    }

    pub fn provide_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> Option<GotoDefinitionResponse> {
        let pos = params.text_document_position_params;
        let uri_key = pos.text_document.uri;
        let analysis = Arc::clone(self.analysis_map.get(&uri_key)?.value());
        let rope = self.document_map.get(&uri_key)?.clone();
        let pos_offset = pos_to_offset(pos.position, &rope).unwrap_or_default();

        let (name, role) = analysis.reference_at_offset(pos_offset)?;

        if role == Some(SymbolRole::TypeAlias)
            || role == Some(SymbolRole::Function)
            || role == Some(SymbolRole::Constant)
        {
            return None;
        }

        let target_role = match role {
            Some(SymbolRole::Equation) => SymbolRole::Declaration,
            _ => SymbolRole::Equation,
        };

        let span = analysis
            .symbol_named(&name, Some(target_role))
            // A stream with no equation, so there is nothing more specific to
            // land on. Safe because type names begin uppercase and stream
            // names lowercase, so this can never reach across the two.
            // def names are lowercase like stream names, so they can clash.
            // That's why the fallback names its role.
            .or_else(|| analysis.symbol_named(&name, role.or(Some(SymbolRole::Declaration))))
            .map(|symbol| symbol.name_span)?;

        let location = Location::new(uri_key, span_to_range(&rope, span));
        Some(GotoDefinitionResponse::Scalar(location))
    }

    pub fn provide_declaration(
        &self,
        params: GotoDeclarationParams,
    ) -> Option<GotoDeclarationResponse> {
        let pos = params.text_document_position_params;
        let uri_key = pos.text_document.uri;
        let analysis = Arc::clone(self.analysis_map.get(&uri_key)?.value());
        let rope = self.document_map.get(&uri_key)?.clone();
        let pos_offset = pos_to_offset(pos.position, &rope).unwrap_or_default();

        let (name, _) = analysis.reference_at_offset(pos_offset)?;

        let span = analysis
            .symbol_named(&name, Some(SymbolRole::Declaration))
            .map(|symbol| symbol.name_span)?;

        let location = Location::new(uri_key, span_to_range(&rope, span));
        Some(GotoDeclarationResponse::Scalar(location))
    }

    // Helper function to create diagnostics from error message and range
    async fn logger(&self, mes: String, level: MessageType) {
        self.client.log_message(level, mes).await;
    }

    pub fn provide_inlay_hints(&self, params: InlayHintParams) -> Option<Vec<InlayHint>> {
        let doc = params.text_document;
        let uri_key = doc.uri;
        let analysis = Arc::clone(self.analysis_map.get(&uri_key)?.value());
        let rope = self.document_map.get(&uri_key)?.clone();

        let hints = analysis
            .symbol_spans
            .iter()
            .filter(|symbol| symbol.role == SymbolRole::Equation)
            .filter_map(|symbol| {
                let variable = VarName::new(&symbol.name);
                let VariableType::Inferred(ty) = variable_type(&analysis, &variable) else {
                    return None;
                };
                let position = byte_to_pos(&rope, symbol.name_span.end as usize)?;
                if !range_contains(params.range, position) {
                    return None;
                }

                Some(InlayHint {
                    position,
                    label: InlayHintLabel::String(format!(": {ty}")),
                    kind: Some(InlayHintKind::TYPE),
                    text_edits: None,
                    tooltip: None,
                    padding_left: None,
                    padding_right: None,
                    data: None,
                })
            })
            .collect();

        Some(hints)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Variables {
    pub label: String,
    pub kind: CompletionItemKind,
    pub trigger_context: &'static [&'static str],
    pub type_anno: Option<String>,
    pub doc: Option<String>,
    pub detail: String,
}

enum VariableType {
    Annotated(String),
    Inferred(String),
    Unknown,
}

fn variable_type(analysis: &Analysis, variable: &VarName) -> VariableType {
    if let Some(annotated) = analysis
        .spec
        .as_ref()
        .and_then(|spec| spec.type_annotation(variable))
    {
        return VariableType::Annotated(annotated.to_string());
    }

    if let Some(inferred) = analysis
        .typed
        .as_ref()
        .and_then(|typed| typed.type_annotation(variable))
    {
        return VariableType::Inferred(inferred.to_string());
    }

    VariableType::Unknown
}

impl VariableType {
    fn name(&self) -> Option<&str> {
        match self {
            VariableType::Annotated(ty) | VariableType::Inferred(ty) => Some(ty),
            VariableType::Unknown => None,
        }
    }
}

// Convert specification items into completion items for autocompletion
fn get_all_declared_symbols(analysis: &Analysis) -> Vec<Variables> {
    let Some(spec) = analysis.spec.as_ref() else {
        return Vec::new();
    };

    let mut items = Vec::new();

    for name in spec.input_vars() {
        let item = Variables {
            label: name.name(),
            kind: CompletionItemKind::VARIABLE,
            trigger_context: &["expr", "input_stream", "variable"],
            type_anno: variable_type(analysis, name).name().map(str::to_owned),
            doc: stream_documentation(analysis, name),
            detail: "Input Stream".to_string(),
        };
        items.push(item);
    }
    for name in spec.aux_vars() {
        let item = Variables {
            label: name.name(),
            kind: CompletionItemKind::VARIABLE,
            trigger_context: &["expr", "aux_stream", "variable"],
            type_anno: variable_type(analysis, name).name().map(str::to_owned),
            doc: stream_documentation(analysis, name),
            detail: "Auxiliary internal stream variable".to_string(),
        };
        items.push(item);
    }
    for name in spec.output_vars() {
        // Auxiliary variables have their own completion detail and should not be duplicated as outputs.
        if !spec.aux_vars().contains(name) {
            let item = Variables {
                label: name.name(),
                kind: CompletionItemKind::VARIABLE,
                trigger_context: &["expr", "output_stream", "variable"],
                type_anno: variable_type(analysis, name).name().map(str::to_owned),
                doc: stream_documentation(analysis, name),
                detail: "Output Stream".to_string(),
            };
            items.push(item);
        }
    }
    items
}

fn create_item(item: &DsrvBuiltIn) -> CompletionItem {
    CompletionItem {
        label: item.label.to_string(),
        kind: Some(item.kind),
        detail: Some(item.detail.to_string()),
        insert_text: Some(item.insert_text.to_string()),
        insert_text_format: Some(item.insert_text_format),
        documentation: documentation!(item.documentation),
        ..Default::default()
    }
}

fn create_hover_item(item: &DsrvBuiltIn, span: &Span, rope: &Rope) -> Hover {
    let content = hover_doc!(format!(
        "```dsrv\n{}\n```\n---\n{}",
        item.detail,
        item.documentation.trim()
    ));

    Hover {
        contents: content,
        range: Some(Range::new(
            byte_to_pos(&rope, span.start as usize).unwrap_or_default(),
            byte_to_pos(&rope, span.end as usize).unwrap_or_default(),
        )),
    }
}

fn create_variable_hover(
    analysis: &Analysis,
    variable: &VarName,
    span: Span,
    rope: &Rope,
) -> Option<Hover> {
    let Some(spec) = analysis.spec.as_ref() else {
        return create_degraded_variable_hover(analysis, variable, span, rope);
    };

    let resolved = variable_type(analysis, variable);
    let type_str = resolved
        .name()
        .map(|ty| format!(": {ty}"))
        .unwrap_or_default();

    let (stream_kind, stream_text) = if spec.input_vars().contains(variable) {
        ("in", get_builtin_by_label("in")?.documentation)
    } else if spec.aux_vars().contains(variable) {
        ("aux", get_builtin_by_label("aux")?.documentation)
    } else if spec.output_vars().contains(variable) {
        ("out", get_builtin_by_label("out")?.documentation)
    } else {
        ("stream", "stream")
    };

    let documentation = stream_documentation(analysis, variable);
    let text = documentation.as_deref().unwrap_or(stream_text);

    let mut notes = Vec::new();

    if matches!(resolved, VariableType::Inferred(_)) {
        notes.push("*Type inferred; not written in the source.*");
    }

    let info = build_variable_hover_string(stream_kind, variable.name(), type_str, text, notes);

    Some(create_hover_variable(&info, &span, rope))
}

fn wrap_hover(signature: &str, body: Option<&str>, notes: Vec<&str>) -> String {
    let mut result = format!("```dsrv\n{signature}\n```");

    if let Some(body) = body {
        result.push_str("\n---\n");
        result.push_str(body);
    }

    for note in notes {
        result.push_str("\n\n");
        result.push_str(note);
    }

    result
}

fn build_variable_hover_string(
    stream_kind: &str,
    variable_name: String,
    type_str: String,
    text: &str,
    notes: Vec<&str>,
) -> String {
    wrap_hover(
        &format!("{stream_kind} {variable_name}{type_str}"),
        Some(text),
        notes,
    )
}

fn create_hover_variable(s: &str, span: &Span, rope: &Rope) -> Hover {
    let content = hover_doc!(s);
    Hover {
        contents: content,
        range: Some(Range::new(
            byte_to_pos(&rope, span.start as usize).unwrap_or_default(),
            byte_to_pos(&rope, span.end as usize).unwrap_or_default(),
        )),
    }
}

fn create_source_hover(symbol: &SymbolSpan, range: Span, rope: &Rope) -> Option<Hover> {
    let signature = rope
        .get_byte_slice(symbol.span.start as usize..symbol.span.end as usize)?
        .to_string();

    let info = wrap_hover(&signature, symbol.doc.as_deref(), Vec::new());

    Some(create_hover_variable(&info, &range, rope))
}

fn create_degraded_variable_hover(
    analysis: &Analysis,
    variable: &VarName,
    span: Span,
    rope: &Rope,
) -> Option<Hover> {
    let documentation = stream_documentation(analysis, variable)?;

    let info = build_variable_hover_string(
        "stream",
        variable.name(),
        String::new(),
        &documentation,
        vec!["*The file does not parse, so no type is available.*"],
    );

    Some(create_hover_variable(&info, &span, rope))
}

fn role_to_symbol_kind(decl: &Declaration) -> SymbolKind {
    match decl {
        Declaration::Input { .. } => SymbolKind::VARIABLE,
        Declaration::Output { .. } => SymbolKind::FIELD,
        Declaration::Aux { .. } => SymbolKind::PROPERTY,
        Declaration::TypeAlias { .. } => SymbolKind::INTERFACE,
        Declaration::Equation { .. } => SymbolKind::FUNCTION,
    }
}

fn span_to_range(rope: &Rope, span: Span) -> Range {
    Range {
        start: byte_to_pos(&rope, span.start as usize).unwrap_or_default(),
        end: byte_to_pos(&rope, span.end as usize).unwrap_or_default(),
    }
}

fn create_document_symbol(
    analysis: &Analysis,
    rope: &Rope,
    decl: &Declaration,
    children: Option<Vec<DocumentSymbol>>,
) -> DocumentSymbol {
    let (name, detail) = match decl {
        Declaration::Aux { name, .. }
        | Declaration::Input { name, .. }
        | Declaration::Output { name, .. }
        | Declaration::Equation { name, .. } => (
            name.name(),
            variable_type(analysis, name).name().map(str::to_string),
        ),
        Declaration::TypeAlias { name, .. } => (name.to_string(), None),
    };

    let span = decl.span();

    let name_span = analysis
        .symbol_spans
        .iter()
        .find(|symbol| {
            symbol.name == name
                && span.contains_offset(symbol.name_span.start)
                && span.contains_offset(symbol.name_span.end)
        })
        .map_or(span, |symbol| symbol.name_span);

    DocumentSymbol {
        name,
        range: span_to_range(&rope, span),
        selection_range: span_to_range(&rope, name_span),
        kind: role_to_symbol_kind(decl),
        detail,
        children,
        deprecated: None,
        tags: None,
    }
}

fn range_contains(range: Range, position: Position) -> bool {
    range.start <= position && position <= range.end
}

fn stream_documentation(analysis: &Analysis, variable: &VarName) -> Option<String> {
    let name = variable.name();

    let parts: Vec<&str> = [SymbolRole::Declaration, SymbolRole::Equation]
        .into_iter()
        .filter_map(|role| analysis.symbol_named(&name, Some(role)))
        .filter_map(|symbol| symbol.doc.as_deref())
        .collect();

    if parts.is_empty() {
        return None;
    }

    Some(parts.join("\n\n"))
}

fn use_site_symbol<'a>(
    analysis: &'a Analysis,
    tokens: &[TokenData],
    offset: u32,
) -> Option<(&'a SymbolSpan, Span)> {
    let index = tokens
        .iter()
        .position(|token| token.span.contains(&(offset as usize)))?;
    let token = &tokens[index];
    if token.token != Token::Identifier {
        return None;
    }
    let name = token.content.as_str();
    let is_call = tokens
        .get(index + 1)
        .is_some_and(|next| next.token == Token::LParen);

    let symbol = if is_call {
        analysis.symbol_named(name, Some(SymbolRole::Function))?
    } else if analysis.is_lambda_bound(name, offset)
        || is_def_parameter(analysis, tokens, name, offset)
    {
        return None;
    } else {
        analysis.symbol_named(name, Some(SymbolRole::Constant))?
    };
    let span = Span::new(token.span.start as u32, token.span.end as u32);
    Some((symbol, span))
}

fn is_def_parameter(analysis: &Analysis, tokens: &[TokenData], name: &str, offset: u32) -> bool {
    let Some(def) = analysis
        .symbol_spans
        .iter()
        .filter(|symbol| symbol.role == SymbolRole::Function && symbol.span.end <= offset)
        .max_by_key(|symbol| symbol.span.start)
    else {
        return false;
    };

    let body_end = analysis
        .symbol_spans
        .iter()
        .map(|symbol| symbol.span.start)
        .filter(|&start| start >= def.span.end)
        .min()
        .unwrap_or(u32::MAX);
    if offset >= body_end {
        return false;
    }

    let signature = def.span.start as usize..def.span.end as usize;
    tokens.windows(2).any(|pair| {
        signature.contains(&pair[0].span.start)
            && pair[0].token == Token::Identifier
            && pair[1].token == Token::Colon
            && pair[0].content == name
    })
}

#[cfg(test)]
mod test {
    use macro_rules_attribute::apply;
    use trustworthiness_checker::async_test;

    use crate::fixtures;

    use super::*;

    fn position_of(text: &str, needle: &str) -> Position {
        position_of_nth(text, needle, 0)
    }

    fn position_of_nth(text: &str, needle: &str, occurrence: usize) -> Position {
        let offset = text
            .match_indices(needle)
            .nth(occurrence)
            .map(|(offset, _)| offset)
            .unwrap_or_else(|| {
                let total = text.matches(needle).count();
                panic!("{needle:?} occurs {total} times, no occurrence {occurrence}")
            });

        let before = &text[..offset];
        let line_start = before.rfind('\n').map_or(0, |index| index + 1);

        Position::new(
            before.matches('\n').count() as u32,
            (offset - line_start) as u32,
        )
    }

    async fn hover_at(text: &str, needle: &str) -> Option<Hover> {
        let service = fixtures::create_LSP_service();
        let backend = service.inner();
        let uri = fixtures::create_URI_path();
        backend.change(uri.clone(), text).await;

        backend.provide_hover(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: position_of(text, needle),
            },
            work_done_progress_params: Default::default(),
        })
    }

    async fn hover_text_at(text: &str, needle: &str) -> Option<String> {
        match hover_at(text, needle).await?.contents {
            HoverContents::Markup(markup) => Some(markup.value),
            _ => None,
        }
    }

    async fn outline_of(text: &str) -> Vec<DocumentSymbol> {
        let service = fixtures::create_LSP_service();
        let backend = service.inner();
        let uri = fixtures::create_URI_path();
        backend.change(uri.clone(), text).await;

        let response = backend.document_symbols(DocumentSymbolParams {
            text_document: TextDocumentIdentifier { uri },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        });

        match response {
            Some(DocumentSymbolResponse::Nested(symbols)) => symbols,
            Some(DocumentSymbolResponse::Flat(_)) => panic!("expected a nested response"),
            None => panic!("document_symbols returned None: the whole outline was discarded"),
        }
    }

    async fn definition_at(text: &str, needle: &str) -> Option<Range> {
        definition_at_nth(text, needle, 0).await
    }

    async fn definition_at_nth(text: &str, needle: &str, occurrence: usize) -> Option<Range> {
        let service = fixtures::create_LSP_service();
        let backend = service.inner();
        let uri = fixtures::create_URI_path();
        backend.change(uri.clone(), text).await;

        let response = backend.provide_definition(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: position_of_nth(text, needle, occurrence),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })?;

        match response {
            GotoDefinitionResponse::Scalar(location) => Some(location.range),
            _ => panic!("expected a single location"),
        }
    }

    async fn declaration_at_nth(text: &str, needle: &str, occurrence: usize) -> Option<Range> {
        let service = fixtures::create_LSP_service();
        let backend = service.inner();
        let uri = fixtures::create_URI_path();
        backend.change(uri.clone(), text).await;

        let response = backend.provide_declaration(GotoDeclarationParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: position_of_nth(text, needle, occurrence),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })?;

        match response {
            GotoDeclarationResponse::Scalar(location) => Some(location.range),
            _ => panic!("expected a single location"),
        }
    }

    fn whole_document(text: &str) -> Range {
        let past_the_end = text.lines().count() as u32;
        Range::new(Position::new(0, 0), Position::new(past_the_end, 0))
    }

    async fn inlay_hints_in(text: &str, range: Range) -> Vec<InlayHint> {
        let service = fixtures::create_LSP_service();
        let backend = service.inner();
        let uri = fixtures::create_URI_path();
        backend.change(uri.clone(), text).await;

        backend
            .provide_inlay_hints(InlayHintParams {
                text_document: TextDocumentIdentifier { uri },
                range,
                work_done_progress_params: Default::default(),
            })
            .unwrap_or_default()
    }

    async fn inlay_hints_of(text: &str) -> Vec<InlayHint> {
        inlay_hints_in(text, whole_document(text)).await
    }

    fn placed_lables(hints: &[InlayHint]) -> Vec<(Position, String)> {
        hints
            .iter()
            .map(|hint| match &hint.label {
                InlayHintLabel::String(label) => (hint.position, label.clone()),
                InlayHintLabel::LabelParts(_) => panic!("expected a plain string label"),
            })
            .collect()
    }

    fn named<'a>(symbols: &'a [DocumentSymbol], name: &str) -> &'a DocumentSymbol {
        symbols
            .iter()
            .find(|symbol| symbol.name == name)
            .unwrap_or_else(|| {
                let found: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
                panic!("no symbol named {name:?}; found {found:?}")
            })
    }

    #[apply(async_test)]
    async fn test_get_all_declared_symbols() {
        let input = fixtures::input_missing_annotations_simple();
        let analysis = fixtures::analyse_spec(input).await;

        let vars = get_all_declared_symbols(&analysis);

        println!("Declared symbols: {:#?}", vars);

        assert!(
            vars.len() == 3,
            "Expected 3 declared symbols, found {}",
            vars.len()
        );

        let result = vec![
            Variables {
                label: "x".to_string(),
                kind: CompletionItemKind::VARIABLE,
                trigger_context: &["expr", "input_stream", "variable"],
                type_anno: None,
                doc: None,
                detail: "Input Stream".to_string(),
            },
            Variables {
                label: "y".to_string(),
                kind: CompletionItemKind::VARIABLE,
                trigger_context: &["expr", "input_stream", "variable"],
                type_anno: None,
                doc: None,
                detail: "Input Stream".to_string(),
            },
            Variables {
                label: "z".to_string(),
                kind: CompletionItemKind::VARIABLE,
                trigger_context: &["expr", "output_stream", "variable"],
                type_anno: None,
                doc: None,
                detail: "Output Stream".to_string(),
            },
        ];

        assert_eq!(
            vars, result,
            "Declared symbols do not match expected result"
        );
    }

    #[apply(async_test)]
    async fn test_get_all_declared_symbols_complex() {
        let input = fixtures::input_complex_missing_annotations();
        let analysis = fixtures::analyse_spec(input).await;

        let vars = get_all_declared_symbols(&analysis);

        println!("Declared symbols in complex spec: {:#?}", vars);

        assert!(
            vars.len() == 11,
            "Expected 11 declared symbols, found {}",
            vars.len()
        );

        assert!(
            vars[10].label == "safeSwap".to_string(),
            "Expected last declared symbol to be `safeSwap`, found `{}`",
            vars[10].label
        );
        assert!(
            vars[3].label == "swapRequestHelper",
            "Expected 4th declared symbol to be `swapRequestHelper`, found `{}`",
            vars[3].label
        );
    }

    // Realised I never made it able to handle typed variables in the backend.
    // #[apply(async_test)]
    // async fn test_get_all_declared_symbols_typed() {
    //     let input = fixtures::input_typed_valid_simple();
    //     let analysis = fixtures::analyse_spec(input).await;
    //     let spec = analysis.typed.expect("Expected a valid specification");
    //     let vars = get_all_declared_symbols(&spec);
    //     println!("Declared symbols: {:#?}", vars);
    // }

    #[test]
    fn test_create_item() {
        let dsrv = DsrvBuiltIn {
            label: "in",
            kind: CompletionItemKind::KEYWORD,
            trigger_context: &["toplevel"],
            insert_text: "in $1",
            insert_text_format: InsertTextFormat::SNIPPET,
            detail: "in <label> [: <Type>]",
            documentation: "Declares an input stream that provides a sequence of event values to the monitor. The label acts as a variable name in the input namespace in(ϕ)",
        };

        let item = create_item(&dsrv);

        println!("Created completion item: {:#?}", item);

        assert!(
            item.label == "in",
            "Expected label to be `out`, found `{}`",
            item.label
        );

        assert!(
            item.kind == Some(CompletionItemKind::KEYWORD),
            "Expected kind to be `FUNCTION`, found `{:?}`",
            item.kind
        );
    }

    #[test]
    fn test_create_hover_item() {
        let dsrv = DsrvBuiltIn {
            label: "in",
            kind: CompletionItemKind::KEYWORD,
            trigger_context: &["toplevel"],
            insert_text: "in $1",
            insert_text_format: InsertTextFormat::SNIPPET,
            detail: "in <label> [: <Type>]",
            documentation: "Declares an input stream that provides a sequence of event values to the monitor. The label acts as a variable name in the input namespace in(ϕ)",
        };

        let rope = Rope::from_str(fixtures::input_missing_annotations_simple());

        let item = create_hover_item(&dsrv, &Span { start: 1, end: 2 }, &rope);

        println!("Created hover item: {:#?}", item);

        assert!(
            item.contents
                == hover_doc!(format!(
                    "```dsrv\n{}\n```\n---\n{}",
                    dsrv.detail,
                    dsrv.documentation.trim()
                )),
            "Hover contents do not match expected value"
        );

        assert!(
            item.range.unwrap().start
                == Position {
                    line: 0,
                    character: 1
                },
            "Hover range start does not match expected value"
        );
        assert!(
            item.range.unwrap().end
                == Position {
                    line: 0,
                    character: 2
                },
            "Hover range end does not match expected value"
        );
    }

    #[test]
    fn test_create_variable() {
        let rope = Rope::from_str(fixtures::input_missing_annotations_simple());
        let var = format!(
            "```dsrv\n{} {}{}\n```\n---\n{}",
            "in",
            "x",
            "",
            get_builtin_by_label("in").unwrap().documentation
        );

        let item = create_hover_variable(&var, &Span { start: 1, end: 4 }, &rope);

        println!("Created variable hover item: {:#?}", item);

        assert!(
            item.contents == hover_doc!(var),
            "Variable hover contents do not match expected value"
        );

        assert!(
            item.range.unwrap().start
                == Position {
                    line: 0,
                    character: 1
                },
            "Variable hover range start does not match expected value"
        );

        assert!(
            item.range.unwrap().end
                == Position {
                    line: 0,
                    character: 4
                },
            "Variable hover range end does not match expected value"
        );
    }

    #[apply(async_test)]
    async fn test_backend_change_untyped() {
        let service = fixtures::create_LSP_service();
        let backend = service.inner();

        let uri = fixtures::create_URI_path();
        let text = fixtures::input_missing_annotations_simple();

        backend.change(uri.clone(), text).await;

        println!("Backend: {:?}", backend);

        assert!(
            backend.document_map.contains_key(&uri),
            "Document map does not contain the URI after change"
        );

        assert!(
            backend.analysis_map.contains_key(&uri),
            "Analysis map does not contain the URI after change"
        );

        assert!(
            backend.token_map.contains_key(&uri),
            "Token map does not contain the URI after change"
        );
    }

    #[apply(async_test)]
    async fn test_change_complex() {
        let service = fixtures::create_LSP_service();
        let backend = service.inner();

        let uri = fixtures::create_URI_path();
        let text = fixtures::input_complex_missing_annotations();

        backend.change(uri.clone(), text).await;

        println!("Backend after complex change: {:?}", backend);

        assert!(
            backend.document_map.contains_key(&uri),
            "Document map does not contain the URI after complex change"
        );

        assert!(
            backend.analysis_map.contains_key(&uri),
            "Analysis map does not contain the URI after complex change"
        );

        assert!(
            backend.token_map.contains_key(&uri),
            "Token map does not contain the URI after complex change"
        );
    }

    #[apply(async_test)]
    async fn test_change_typed() {
        let service = fixtures::create_LSP_service();
        let backend = service.inner();

        let uri = fixtures::create_URI_path();
        let text = fixtures::input_typed_valid_complex();

        backend.change(uri.clone(), text).await;

        println!("Backend after typed change: {:?}", backend);

        assert!(
            backend.document_map.contains_key(&uri),
            "Document map does not contain the URI after typed change"
        );
        assert!(
            backend.analysis_map.contains_key(&uri),
            "Analysis map does not contain the URI after typed change"
        );
        assert!(
            backend.token_map.contains_key(&uri),
            "Token map does not contain the URI after typed change"
        );
    }

    #[apply(async_test)]
    async fn test_backend_new() {
        let service = fixtures::create_LSP_service();
        let backend = service.inner();

        println!("Backend: {:?}", backend);

        assert!(
            backend.document_map.is_empty(),
            "Document map should be empty on new backend"
        );
        assert!(
            backend.analysis_map.is_empty(),
            "Analysis map should be empty on new backend"
        );
        assert!(
            backend.token_map.is_empty(),
            "Token map should be empty on new backend"
        );
    }

    #[apply(async_test)]
    async fn test_get_completion() {
        let service = fixtures::create_LSP_service();
        let backend = service.inner();
        let uri = fixtures::create_URI_path();

        // Test completion with  valid text
        let text = fixtures::input_missing_annotations_simple();

        backend.change(uri.clone(), text).await;
        // println!("Backend: {:?}", backend.token_map);

        let params = CompletionParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position {
                    line: 4,
                    character: 10,
                },
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: None,
        };

        let completion = backend.get_completion(params).unwrap();
        assert!(!completion.is_empty(), "Expected completions");
    }

    #[apply(async_test)]
    async fn test_provide_hover() {
        let service = fixtures::create_LSP_service();
        let backend = service.inner();

        let uri = fixtures::create_URI_path();
        let text = fixtures::input_missing_annotations_simple(); // "in x\nin y\nout z\nz = x + y"

        backend.change(uri.clone(), text).await;

        let params = HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position {
                    line: 0,
                    character: 3,
                }, // 'x'
            },
            work_done_progress_params: Default::default(),
        };

        let hover = backend.provide_hover(params);

        println!("Hover result: {:#?}", hover);

        assert!(
            hover.is_some(),
            "Expected hover information for variable 'x'"
        );
    }

    #[apply(async_test)]
    async fn test_hover_typed() {
        let service = fixtures::create_LSP_service();
        let backend = service.inner();

        let uri = fixtures::create_URI_path();
        let text = fixtures::input_typed_valid_simple();

        backend.change(uri.clone(), text).await;
        let params = HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position {
                    line: 3,
                    character: 6,
                }, // 'x'
            },
            work_done_progress_params: Default::default(),
        };

        let hover = backend.provide_hover(params);
        println!("Hover result for typed variable: {:#?}", hover);

        assert!(
            hover.is_some(),
            "Expected hover information for typed variable 'x'"
        );

        assert!(
            hover.unwrap().contents
                == hover_doc!(format!(
                    "```dsrv\nin x: Int\n```\n---\nDeclares an input stream that provides a sequence of event values to the monitor. The label acts as a variable name in the input namespace in(ϕ)"
                )),
            "Hover contents do not match expected value for typed variable 'x'"
        );
    }

    #[apply(async_test)]
    async fn test_hover_empty() {
        let service = fixtures::create_LSP_service();
        let backend = service.inner();

        let uri = fixtures::create_URI_path();
        let text = fixtures::input_empty();

        backend.change(uri.clone(), text).await;

        let params = HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position {
                    line: 0,
                    character: 0,
                },
            },
            work_done_progress_params: Default::default(),
        };

        let hover = backend.provide_hover(params);

        println!("Hover result for empty document: {:#?}", hover);

        assert!(
            hover.is_none(),
            "Expected no hover information for empty document"
        );
    }

    #[apply(async_test)]
    async fn test_get_completion_empty() {
        let service = fixtures::create_LSP_service();
        let backend = service.inner();
        let uri = fixtures::create_URI_path();

        // Test completion with empty text
        let text = fixtures::input_empty();

        backend.change(uri.clone(), text).await;

        let params = CompletionParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position {
                    line: 0,
                    character: 0,
                },
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: None,
        };

        let completion = backend.get_completion(params).unwrap();

        println!("Completion result for empty document: {:#?}", completion);

        assert!(
            !completion.is_empty(),
            "Expected completions for empty document"
        );

        assert!(
            completion.len() == 4,
            "Expected 4 completions (in, out, aux, var) for empty document, found {}",
            completion.len()
        );
        assert!(
            completion[0].label == "in".to_string(),
            "Expected first completion to be `in`, found `{}`",
            completion[0].label
        );
    }

    #[apply(async_test)]
    async fn test_logger() {
        let service = fixtures::create_LSP_service();
        let backend = service.inner();

        // Test logging an info message
        backend
            .logger("This is an info message".to_string(), MessageType::INFO)
            .await;

        // Test logging a warning message
        backend
            .logger(
                "This is a warning message".to_string(),
                MessageType::WARNING,
            )
            .await;

        // Test logging an error message
        backend
            .logger("This is an error message".to_string(), MessageType::ERROR)
            .await;

        // Can't really assert anything here, but at least we can check that the function runs without panicking and logs the messages to the client.
        assert!(true, "Logger function executed without panicking")
    }

    #[apply(async_test)]
    async fn test_lambdas_and_folds_completion_and_hover() {
        let service = fixtures::create_LSP_service();
        let backend = service.inner();
        let uri = fixtures::create_URI_path();
        let text = fixtures::input_lambdas_and_folds();

        backend.change(uri.clone(), text).await;

        let map_line = text.lines().nth(8).unwrap();
        let completion = backend
            .get_completion(CompletionParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position {
                        line: 8,
                        character: (map_line.find("x *").unwrap() + 3) as u32,
                    },
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: None,
            })
            .expect("valid lambda document should have completion results");
        assert!(
            completion.iter().any(|item| item.label == "samples"),
            "variable completion lost the real specification: {completion:#?}"
        );

        let map_start = map_line.find("List.map").unwrap() as u32;
        let map_hover = backend.provide_hover(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(8, map_start),
            },
            work_done_progress_params: Default::default(),
        });
        let Some(Hover {
            contents: HoverContents::Markup(contents),
            ..
        }) = map_hover
        else {
            panic!("expected List.map hover information");
        };
        assert!(contents.value.contains("List.map"));

        let samples_start = map_line.find("samples").unwrap() as u32;
        let samples_hover = backend.provide_hover(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: Position::new(8, samples_start),
            },
            work_done_progress_params: Default::default(),
        });
        let Some(Hover {
            contents: HoverContents::Markup(contents),
            ..
        }) = samples_hover
        else {
            panic!("expected lambda expression variable hover information");
        };
        assert!(contents.value.contains("in samples: List<Int>"));
    }

    #[apply(async_test)]
    async fn semantic_errors_keep_hover_and_completion_available() {
        for text in [
            "in x\nin x\nout y\ny = x",
            "in shared\nout shared\nshared = 1",
        ] {
            let service = fixtures::create_LSP_service();
            let backend = service.inner();
            let uri = fixtures::create_URI_path();
            backend.change(uri.clone(), text).await;

            assert!(
                backend
                    .provide_hover(HoverParams {
                        text_document_position_params: TextDocumentPositionParams {
                            text_document: TextDocumentIdentifier { uri: uri.clone() },
                            position: Position::new(0, 3),
                        },
                        work_done_progress_params: Default::default(),
                    })
                    .is_some(),
                "semantic failure removed declaration hover for {text:?}"
            );
            let completion = backend
                .get_completion(CompletionParams {
                    text_document_position: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri },
                        position: Position::new(3.min(text.lines().count() as u32 - 1), 4),
                    },
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                    context: None,
                })
                .expect("semantic failure should retain completion");
            assert!(!completion.is_empty());
        }
    }

    #[apply(async_test)]
    async fn test_parse_failure_replaces_previous_analysis() {
        let service = fixtures::create_LSP_service();
        let backend = service.inner();
        let uri = fixtures::create_URI_path();
        let valid = fixtures::input_missing_annotations_simple();
        let invalid = fixtures::input_untyped_invalid_simple();

        backend.change(uri.clone(), valid).await;
        let valid_hover = backend.provide_hover(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(0, 3),
            },
            work_done_progress_params: Default::default(),
        });
        assert!(valid_hover.is_some());

        backend.change(uri.clone(), invalid).await;

        let analysis = Arc::clone(
            backend
                .analysis_map
                .get(&uri)
                .expect("the lexer-only analysis is kept")
                .value(),
        );
        assert!(analysis.spec.is_none());
        assert!(analysis.typed.is_none());

        assert!(
            backend
                .provide_hover(HoverParams {
                    text_document_position_params: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        position: Position::new(0, 3),
                    },
                    work_done_progress_params: Default::default(),
                })
                .is_none()
        );

        let completion = backend
            .get_completion(CompletionParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(2, 3),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: None,
            })
            .expect("completion is no longer refused outright");

        assert!(
            completion
                .iter()
                .all(|item| item.label != "x" && item.label != "z"),
            "{completion:?}"
        );

        assert_eq!(backend.document_map.get(&uri).unwrap().to_string(), invalid);
    }

    #[apply(async_test)]
    async fn hover_shows_an_inferred_type_and_says_it_is_inferred() {
        let text = fixtures::input_inferred_from_annotated_inputs();

        let value = hover_text_at(text, "value").await.expect("hover on value");
        assert!(value.contains(": Int"), "{value}");
        assert!(value.contains("inferred"), "{value}");

        let flags = hover_text_at(text, "flags").await.expect("hover on flags");
        assert!(flags.contains("List<Bool>"), "{flags}");

        let greeting = hover_text_at(text, "greeting")
            .await
            .expect("hover on greeting");
        assert!(greeting.contains(": Str"), "{greeting}");
    }

    #[apply(async_test)]
    async fn hover_distinguishes_a_written_annotation_from_an_inferred_type() {
        let text = fixtures::input_mixed_annotated_and_inferred();

        let annotated = hover_text_at(text, "annotated")
            .await
            .expect("hover on annotated");
        assert!(annotated.contains(": Int"), "{annotated}");
        assert!(
            !annotated.contains("inferred"),
            "a written annotation must not be reported as inferred: {annotated}"
        );

        let inferred = hover_text_at(text, "inferred")
            .await
            .expect("hover on inferred");
        assert!(inferred.contains(": Int"), "{inferred}");
        assert!(inferred.contains("inferred"), "{inferred}");
    }

    #[apply(async_test)]
    async fn hover_reports_no_type_for_a_stream_without_an_annotation() {
        let text = fixtures::input_missing_annotations_simple();

        let hover = hover_text_at(text, "x").await.expect("hover on x");
        assert!(
            hover.contains("```dsrv\nin x\n```"),
            "a stream with no annotation has no type to show: {hover}"
        );
        assert!(
            !hover.contains("inferred"),
            "nothing was inferred here: {hover}"
        );
    }

    #[apply(async_test)]
    async fn the_outline_has_one_entry_per_stream_in_source_order() {
        let symbols = outline_of(fixtures::input_typed_valid_simple()).await;

        let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["x", "y", "z"]);
    }

    #[apply(async_test)]
    async fn a_declaration_selects_only_its_name() {
        let symbols = outline_of(fixtures::input_typed_valid_simple()).await;
        let x = named(&symbols, "x");

        assert_eq!(x.range.start, Position::new(0, 0));
        assert_eq!(
            x.selection_range,
            Range::new(Position::new(0, 3), Position::new(0, 4))
        );
        assert_ne!(x.range, x.selection_range);
    }

    #[apply(async_test)]
    async fn an_equation_becomes_a_child_pointing_at_its_own_line() {
        let symbols = outline_of(fixtures::input_typed_valid_simple()).await;
        let z = named(&symbols, "z");

        let children = z.children.as_ref().expect("z has its equation as a child");
        assert_eq!(children.len(), 1);

        let equation = &children[0];
        assert_eq!(equation.name, "z");

        assert_eq!(z.selection_range.start.line, 2);
        assert_eq!(equation.selection_range.start.line, 4);
    }

    #[apply(async_test)]
    async fn an_equation_with_no_declaration_stands_on_its_own() {
        let symbols = outline_of("x = 1").await;

        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "x");
        assert!(symbols[0].children.is_none());
    }

    #[apply(async_test)]
    async fn a_type_alias_appears_and_does_not_discard_the_outline() {
        let symbols = outline_of(fixtures::input_type_alias_and_complex_types()).await;

        let alias = named(&symbols, "NestedList");
        assert_eq!(alias.kind, SymbolKind::INTERFACE);
        assert!(alias.detail.is_none(), "an alias has no stream type");

        assert!(symbols.len() > 1, "the other declarations are still there");
    }

    #[apply(async_test)]
    async fn the_outline_shows_inferred_types() {
        let symbols = outline_of(fixtures::input_inferred_from_annotated_inputs()).await;
        let value = named(&symbols, "value");

        assert_eq!(value.detail.as_deref(), Some("Int"));
    }

    #[apply(async_test)]
    async fn a_lambda_parameter_does_not_resolve_to_a_stream_of_the_same_name() {
        let text = fixtures::input_lambda_shadows_an_input();

        assert_eq!(
            definition_at(text, "x * 2").await,
            None,
            "a name bound by the lambda must not resolve to `in x`"
        );
    }

    #[apply(async_test)]
    async fn the_lambda_guard_leaves_ordinary_references_alone() {
        let text = fixtures::input_lambda_shadows_an_input();

        let range = definition_at(text, "samples)")
            .await
            .expect("samples resolves to its declaration");

        assert_eq!(range.start.line, 0);
    }

    #[apply(async_test)]
    async fn a_use_of_an_input_goes_to_its_declaration() {
        let text = fixtures::input_counter();

        assert_eq!(
            definition_at_nth(text, "x", 1).await,
            Some(Range::new(Position::new(0, 3), Position::new(0, 4)))
        );
    }

    #[apply(async_test)]
    async fn a_declaration_goes_to_the_equation_that_defines_it() {
        let text = fixtures::input_counter();

        assert_eq!(
            definition_at_nth(text, "z", 0).await,
            Some(Range::new(Position::new(2, 0), Position::new(2, 1)))
        );
    }

    #[apply(async_test)]
    async fn an_equations_left_hand_side_goes_to_the_declaration() {
        let text = fixtures::input_counter();

        assert_eq!(
            definition_at_nth(text, "z", 1).await,
            Some(Range::new(Position::new(1, 4), Position::new(1, 5)))
        );
    }

    #[apply(async_test)]
    async fn a_use_inside_its_own_equation_goes_to_that_equation() {
        let text = fixtures::input_counter();

        assert_eq!(
            definition_at_nth(text, "z", 2).await,
            Some(Range::new(Position::new(2, 0), Position::new(2, 1)))
        );
    }

    #[apply(async_test)]
    async fn an_input_declaration_resolves_to_itself() {
        let text = fixtures::input_counter();

        assert_eq!(
            definition_at_nth(text, "x", 0).await,
            Some(Range::new(Position::new(0, 3), Position::new(0, 4)))
        );
    }

    #[apply(async_test)]
    async fn a_use_inside_its_own_equation_goes_to_declaration() {
        let text = fixtures::input_counter();

        assert_eq!(
            declaration_at_nth(text, "z", 2).await,
            Some(Range::new(Position::new(1, 4), Position::new(1, 5)))
        );
    }

    #[apply(async_test)]
    async fn a_use_on_a_stream_without_declaration_returns_none() {
        let text = fixtures::input_inferred_from_annotated_inputs();

        assert_eq!(
            declaration_at_nth(text, "value", 0).await,
            None,
            "a stream defined only by an equation has no declaration"
        );
    }

    #[apply(async_test)]
    async fn an_equation_without_a_declaration_gets_its_inferred_type() {
        let text = fixtures::input_inferred_from_annotated_inputs();
        let hints = inlay_hints_of(text).await;

        assert_eq!(
            placed_lables(&hints),
            vec![
                (Position::new(3, 5), ": Int".to_owned()),
                (Position::new(4, 7), ": Int".to_owned()),
                (Position::new(5, 8), ": Str".to_owned()),
                (Position::new(6, 5), ": List<Bool>".to_owned()),
            ]
        );

        assert!(
            hints
                .iter()
                .all(|hint| hint.kind == Some(InlayHintKind::TYPE))
        );
    }

    #[apply(async_test)]
    async fn a_fully_declared_model_gets_no_hints() {
        let hints = inlay_hints_of(fixtures::input_counter()).await;
        assert!(
            hints.is_empty(),
            "a fully declared model needs no hints, got {:?}",
            placed_lables(&hints)
        );
    }

    #[apply(async_test)]
    async fn hints_outside_the_requested_range_are_left_out() {
        let text = fixtures::input_inferred_from_annotated_inputs();

        let hints =
            inlay_hints_in(text, Range::new(Position::new(4, 0), Position::new(4, 100))).await;

        assert_eq!(
            placed_lables(&hints),
            vec![(Position::new(4, 7), ": Int".to_owned())]
        );
    }

    #[apply(async_test)]
    async fn a_multi_line_range_keeps_hints_whose_column_precedes_its_start() {
        let text = fixtures::input_inferred_from_annotated_inputs();

        let hints =
            inlay_hints_in(text, Range::new(Position::new(4, 6), Position::new(6, 20))).await;

        assert_eq!(
            placed_lables(&hints),
            vec![
                (Position::new(4, 7), ": Int".to_owned()),
                (Position::new(5, 8), ": Str".to_owned()),
                (Position::new(6, 5), ": List<Bool>".to_owned()),
            ]
        );
    }

    #[apply(async_test)]
    async fn a_model_that_does_not_type_check_gets_no_hints() {
        let hints = inlay_hints_of("in x: Int\nin y: Str\nvalue = x + y").await;

        assert!(
            hints.is_empty(),
            "a model that does not type check needs no hints, got {:?}",
            placed_lables(&hints)
        );
    }

    #[apply(async_test)]
    async fn hover_shows_documentation_written_above_a_declaration() {
        let text = "/// The sensor reading.\nin x: Int\nout z: Int\nz = x + 1";

        let hover = hover_text_at(text, "x: Int").await.expect("hover on x");
        assert!(hover.contains("The sensor reading."), "{hover}");

        let builtin = get_builtin_by_label("in")
            .expect("in is a builtin")
            .documentation;
        assert!(
            !hover.contains(builtin),
            "the author's description should stand alone: {hover}"
        );
    }

    #[apply(async_test)]
    async fn hover_shows_documentation_written_above_an_equation() {
        let text = "in x: Int\nout z: Int\n/// One more than the reading.\nz = x + 1";

        let hover = hover_text_at(text, "z = x").await.expect("hover on z");
        assert!(hover.contains("One more than the reading."), "{hover}");
    }

    #[apply(async_test)]
    async fn hover_shows_both_descriptions_declaration_first() {
        let text = "in x: Int\n\
                          /// The running total.\n\
                          out z: Int\n\
                          \n\
                          /// Adds the reading to the previous total.\n\
                          z = default(z[1], 0) + x";

        let hover = hover_text_at(text, "z: Int").await.expect("hover on z");

        assert!(
            hover.contains("The running total.\n\nAdds the reading to the previous total."),
            "{hover}"
        );
    }

    #[apply(async_test)]
    async fn hover_on_an_undocumented_stream_still_explains_the_keyword() {
        let text = "in x: Int\nout z: Int\nz = x + 1";

        let hover = hover_text_at(text, "z: Int").await.expect("hover on z");

        let builtin = get_builtin_by_label("out")
            .expect("out is a builtin")
            .documentation;
        assert!(hover.contains(builtin), "{hover}");
    }

    #[apply(async_test)]
    async fn hover_on_an_indexed_reference_describes_the_stream() {
        let text = "in reading: Int\n\
                    /// The running total.\n\
                    out total: Int\n\
                    total = default(total[1], 0) + reading";

        let hover = hover_text_at(text, "total[1]")
            .await
            .expect("hover on total[1]");

        assert!(hover.contains("The running total."), "{hover}");
        assert!(hover.contains("out total: Int"), "{hover}");

        let operator = get_builtin_by_label("SIndex")
            .expect("SIndex is a builtin")
            .documentation;
        assert!(!hover.contains(operator), "{hover}");
    }

    #[apply(async_test)]
    async fn hover_shows_documentation_in_a_spec_that_does_not_parse() {
        let text = "in reading: Int\n\
                    /// The running total.\n\
                    out total: Int\n\
                    total = default(total[1], 0) +";

        let hover = hover_text_at(text, "total = ")
            .await
            .expect("hover on definition of total");

        assert!(hover.contains("The running total."), "{hover}");
        assert!(hover.contains("stream total"), "{hover}");
    }

    #[apply(async_test)]
    async fn hover_claims_no_type_in_a_spec_that_does_not_parse() {
        let text = "in reading: Int\n\
                    /// The running total.\n\
                    out total: Int\n\
                    total = default(total[1], 0) +";

        let hover = hover_text_at(text, "total = ")
            .await
            .expect("hover on definition of total");

        assert!(!hover.contains(": Int"), "{hover}");
    }

    #[apply(async_test)]
    async fn hover_inside_an_expression_is_absent_while_the_spec_does_not_parse() {
        let text = "in reading: Int\n\
                    /// The running total.\n\
                    out total: Int\n\
                    total = default(total[1], 0) +";

        assert!(hover_text_at(text, "total[1]").await.is_none());
    }

    #[apply(async_test)]
    async fn hover_is_absent_for_an_undocumented_stream_that_does_not_parse() {
        let text = "in reading: Int\nout total: Int\ntotal = default(total[1], 0) +";
        assert!(hover_text_at(text, "total: Int").await.is_none());
    }

    #[apply(async_test)]
    async fn hover_on_a_type_alias_shows_the_declaration() {
        let text = "use experimental::high_level_dsrv\n\
                          in x: Int\n\
                          /// A list of lists.\n\
                          type NestedList<X> = List<List<X>>\n\
                          out nested: NestedList<Int>\n\
                          nested = List(List(x, x + 1))";

        let hover = hover_text_at(text, "NestedList<X>")
            .await
            .expect("hover on the alias");

        assert!(
            hover.contains("type NestedList<X> = List<List<X>>"),
            "{hover}"
        );
        assert!(hover.contains("A list of lists."), "{hover}");

        assert!(!hover.contains("stream"), "{hover}");
    }

    #[apply(async_test)]
    async fn hover_on_a_def_shows_its_signature_and_description() {
        let hover = hover_text_at(fixtures::input_documented_def(), "double(x")
            .await
            .expect("hover on the def");

        assert!(hover.contains("def double(x: Int) -> Int"), "{hover}");
        assert!(hover.contains("Doubles its input."), "{hover}");

        assert!(!hover.contains("x * 2"), "{hover}");
        assert!(!hover.contains("stream"), "{hover}");
    }

    #[apply(async_test)]
    async fn a_def_name_has_no_definition_to_jump_to() {
        assert!(
            definition_at(fixtures::input_documented_def(), "double(x")
                .await
                .is_none()
        );
    }

    #[apply(async_test)]
    async fn hover_on_a_const_shows_its_value_and_description() {
        let hover = hover_text_at(fixtures::input_documented_const(), "limit:")
            .await
            .expect("hover on the const");

        assert!(hover.contains("const limit: Int = 3"), "{hover}");
        assert!(
            hover.contains("The most retries before giving up."),
            "{hover}"
        );

        assert!(!hover.contains("stream"), "{hover}");
    }

    #[apply(async_test)]
    async fn hover_on_a_def_call_shows_the_def_and_highlights_the_call() {
        let text = fixtures::input_documented_def();
        let hover = hover_at(text, "double(a)")
            .await
            .expect("hover on the call");

        let HoverContents::Markup(markup) = &hover.contents else {
            panic!("expected markup, got {hover:?}");
        };
        assert!(
            markup.value.contains("def double(x: Int) -> Int"),
            "{markup:?}"
        );
        assert!(markup.value.contains("Doubles its input."), "{markup:?}");

        // The call is highlighted, not the declaration two lines up.
        let start = position_of(text, "double(a)");
        let end = Position::new(start.line, start.character + "double".len() as u32);
        assert_eq!(hover.range, Some(Range::new(start, end)));
    }

    #[apply(async_test)]
    async fn hover_on_a_const_use_shows_the_const() {
        let hover = hover_text_at(fixtures::input_documented_const(), "limit\n")
            .await
            .expect("hover on the use");

        assert!(hover.contains("const limit: Int = 3"), "{hover}");
        assert!(
            hover.contains("The most retries before giving up."),
            "{hover}"
        );
    }

    #[apply(async_test)]
    async fn hover_on_an_argument_of_a_call_is_still_a_stream_hover() {
        let hover = hover_text_at(fixtures::input_documented_def(), "a)")
            .await
            .expect("hover on the argument");

        assert!(hover.contains("stream"), "{hover}");
        assert!(!hover.contains("Doubles its input."), "{hover}");
    }

    #[apply(async_test)]
    async fn a_parameter_named_like_a_const_does_not_show_the_const() {
        let hover = hover_text_at(fixtures::input_parameter_shadowing_const(), "limit + 1")
            .await
            .unwrap_or_default();

        assert!(
            !hover.contains("The most retries before giving up."),
            "{hover}"
        );
    }
}
