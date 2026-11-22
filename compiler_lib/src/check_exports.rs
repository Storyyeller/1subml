// Copyright (c) 2026 Robert Grosse. All rights reserved.
use std::collections::HashMap;
use std::collections::HashSet;

use crate::ast::StringId;
use crate::core::*;
use crate::spans::*;
use crate::type_errors::HoleSrc;
use crate::typeck::TypeBinding;
use crate::types::*;

type Result<T> = std::result::Result<T, SpannedError>;

/// Checks that a parsed export type is complete, meaning that it contains no inference variables
/// and does not refer to any types defined in the current file. (The export's own abstract type
/// members are fine since they are still poly vars at this point and are only pinned afterwards.)
struct ExportTypeChecker<'a> {
    core: &'a TypeCheckerCore,
    strings: &'a lasso::Rodeo,
    /// Nodes with index >= first_export_node were created while parsing the export type itself,
    /// while older nodes come from type aliases or imports.
    first_export_node: usize,

    seen: HashSet<TypeNodeInd>,
    // Nodes to visit along with the span in the export type which (transitively) referenced them.
    stack: Vec<(TypeNodeInd, Span)>,
}
impl ExportTypeChecker<'_> {
    /// Returns the entries of a map sorted by name, so that the traversal order (and hence which
    /// error gets reported) doesn't depend on hash iteration order. Sorts by the resolved string
    /// rather than the StringId to match the order used for templates (see sort_and_dedup).
    fn sorted<'m, T>(&self, m: &'m HashMap<StringId, T>) -> Vec<&'m T> {
        let mut v: Vec<_> = m.iter().collect();
        v.sort_by_key(|(name, _)| self.strings.resolve(name));
        v.into_iter().map(|(_, t)| t).collect()
    }

    fn push(&mut self, ind: TypeNodeInd, ref_span: Span) {
        if self.seen.insert(ind) {
            self.stack.push((ind, ref_span));
        }
    }

    fn check_tycon(&self, ind: TyConDefInd, use_span: Span) -> Result<()> {
        // Custom tycons which weren't loaded from an imported module were defined in the current file.
        if let TyConDef::Custom(def) = self.core.tycons.get(ind)
            && def.imported_from.is_none()
        {
            let name = def.name.to_str(self.strings);
            return Err(SpannedError::new2(
                "TypeError: Export type annotation refers to file-local type.\nHint: Consider exporting the type as an abstract type, e.g. export {type T; ...};",
                use_span,
                format!("Note: Type {} is defined here:", name),
                def.span,
            ));
        }
        Ok(())
    }

    fn check_binding(&mut self, binding: &TypeBinding, ref_span: Span) -> Result<()> {
        match binding {
            TypeBinding::Con(ind) => self.check_tycon(*ind, ref_span)?,
            TypeBinding::Types((v, u), _) => {
                self.push(v.0, ref_span);
                self.push(u.0, ref_span);
            }
        }
        Ok(())
    }

    fn visit(&mut self, ind: TypeNodeInd, ref_span: Span) -> Result<()> {
        // TOP and BOT have no corresponding node.
        let Some(node) = self.core.r.get(ind) else {
            return Ok(());
        };
        let is_export_node = ind.i() >= self.first_export_node;

        match node {
            TypeNode::Var(data) => {
                let hole_span = match data.src {
                    HoleSrc::Explicit(span) => span,
                    _ => return Err(ice().into()), // other types of holes should not show up in type annotations anyway
                };
                let mut e =
                    SpannedError::new1("TypeError: Export type annotations can't contain inferred types.", hole_span);
                if !is_export_node {
                    e.push("Note: Type is exported here:", ref_span);
                }
                return Err(e);
            }
            TypeNode::Value((head, span)) => {
                let ref_span = if is_export_node { *span } else { ref_span };

                use VTypeHead::*;
                match head {
                    VCaseUnion(cases) => {
                        for v in cases {
                            self.push(v.0, ref_span);
                        }
                    }
                    VTop => {}
                    VFunc { arg, ret, .. } => {
                        self.push(arg.0, ref_span);
                        self.push(ret.0, ref_span);
                    }
                    VObj { fields, aliases } => {
                        for (v, u, field_span) in self.sorted(fields) {
                            let ref_span = if is_export_node { *field_span } else { ref_span };
                            self.push(v.0, ref_span);
                            if let Some(u) = u {
                                self.push(u.0, ref_span);
                            }
                        }
                        for binding in self.sorted(aliases) {
                            self.check_binding(binding, ref_span)?;
                        }
                    }
                    VCase { case: (_, v) } => self.push(v.0, ref_span),
                    VConstructorApplication(data) => {
                        self.push(data.tycon.0, ref_span);
                        for (p1, p2) in data.params.0.iter() {
                            if let Some(p) = p1 {
                                self.push(p.0, ref_span);
                            }
                            if let Some(p) = p2 {
                                self.push(p.0, ref_span);
                            }
                        }
                    }
                    VTypeConstructor(data) => self.check_tycon(data.category, ref_span)?,
                    // Ephemeral poly types only exist in the types compared by subsumption checks.
                    VEphemeralPoly(..) => return Err(ice().into()),
                }
            }
            TypeNode::Use((head, span, _)) => {
                let ref_span = if is_export_node { *span } else { ref_span };

                use UTypeHead::*;
                match head {
                    UBot => {}
                    UFunc { arg, ret, .. } => {
                        self.push(arg.0, ref_span);
                        self.push(ret.0, ref_span);
                    }
                    UObj { fields } => {
                        for (_, (u, v, field_span)) in fields {
                            let ref_span = if is_export_node { *field_span } else { ref_span };
                            self.push(u.0, ref_span);
                            if let Some(v) = v {
                                self.push(v.0, ref_span);
                            }
                        }
                    }
                    UCase(data) => {
                        // Wildcards are only created by match patterns, not type annotations.
                        if !data.case_wildcards.is_empty() || data.wildcard.is_some() {
                            return Err(ice().into());
                        }
                        for u in self.sorted(&data.cases) {
                            self.push(u.0, ref_span);
                        }
                    }
                    UConstructorApplication(data) => {
                        self.push(data.tycon.0, ref_span);
                        for (p1, p2) in data.params.0.iter() {
                            if let Some(p) = p1 {
                                self.push(p.0, ref_span);
                            }
                            if let Some(p) = p2 {
                                self.push(p.0, ref_span);
                            }
                        }
                    }
                    UTypeConstructor(data) => self.check_tycon(data.category, ref_span)?,
                    // Intersections are only created by match patterns and filters by unification.
                    UIntersection(..) | UFilterOutConstructors(..) => return Err(ice().into()),
                    // Ephemeral poly types only exist in the types compared by subsumption checks.
                    UEphemeralPoly(..) => return Err(ice().into()),
                }
            }
            // Parsed type annotations never contain unification nodes or placeholders.
            TypeNode::LazyUse(..) | TypeNode::Placeholder => return Err(ice().into()),
        }
        Ok(())
    }
}

pub fn check_export_type(
    core: &TypeCheckerCore,
    strings: &lasso::Rodeo,
    first_export_node: usize,
    ty: Value,
    span: Span,
) -> Result<()> {
    let mut checker = ExportTypeChecker {
        core,
        strings,
        first_export_node,
        seen: HashSet::new(),
        stack: Vec::new(),
    };
    checker.push(ty.0, span);
    while let Some((ind, ref_span)) = checker.stack.pop() {
        checker.visit(ind, ref_span)?;
    }
    Ok(())
}
