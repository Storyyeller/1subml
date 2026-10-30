// Copyright (c) 2026 Robert Grosse. All rights reserved.
use std::collections::HashMap;
use std::iter::zip;

use crate::core::*;
use crate::spans::*;
use crate::typeck::TypeBinding;
use crate::types::*;

/// The externally visible type of a module file, which is all that importers of the file can see.
///
/// This is a self-contained copy of the type graph reachable from the exported value. Nodes refer
/// to each other via indices into the nodes list rather than nodes in the TypeCheckerCore.
/// Since export types are fully annotated, there are no inference variables, and hence the
/// flow edges between nodes don't matter and don't need to be copied.
pub struct Interface {
    nodes: Vec<InterfaceNode>,
    root: Value,
}

enum InterfaceNode {
    Value(VTypeHead, Span),
    Use(UTypeHead, Span),
}

impl Interface {
    pub fn extract(core: &TypeCheckerCore, root: Value) -> Result<Self, ICE> {
        let mut m = Extractor::default();
        let root = m.v(root)?;

        let mut nodes = Vec::new();
        while let Some(&ind) = m.revm.get(nodes.len()) {
            nodes.push(match core.r.get(ind).ok_or_else(ice)? {
                TypeNode::Value((head, span)) => InterfaceNode::Value(map_vhead(&mut m, head)?, *span),
                TypeNode::Use((head, span, _)) => InterfaceNode::Use(map_uhead(&mut m, head)?, *span),
                // Export types can't contain inference variables or unification nodes.
                _ => return Err(ice()),
            });
        }

        Ok(Self { nodes, root })
    }

    /// Creates a new copy of the interface types in core, returning the root value.
    pub fn load(&self, core: &mut TypeCheckerCore) -> Result<Value, ICE> {
        // First create placeholders for every node, since nodes can refer to each other cyclically.
        let inds: Vec<_> = self
            .nodes
            .iter()
            .map(|node| match node {
                InterfaceNode::Value(..) => core.val_placeholder().0,
                InterfaceNode::Use(..) => core.use_placeholder().0,
            })
            .collect();

        let mut m = Loader(&inds);
        for (node, &ind) in zip(&self.nodes, &inds) {
            match node {
                InterfaceNode::Value(head, span) => core.set_val(Value(ind), map_vhead(&mut m, head)?, *span)?,
                InterfaceNode::Use(head, span) => core.set_use(Use(ind), map_uhead(&mut m, head)?, *span)?,
            }
        }
        m.v(self.root)
    }
}

/// Maps core node indices to interface node indices, recording the nodes to copy.
#[derive(Default)]
struct Extractor {
    m: HashMap<TypeNodeInd, TypeNodeInd>,
    revm: Vec<TypeNodeInd>, // values of m index into this table and return the original (core) node index
}
impl NodeMap for Extractor {
    fn map(&mut self, ind: TypeNodeInd) -> Result<TypeNodeInd, ICE> {
        Ok(*self.m.entry(ind).or_insert_with(|| {
            self.revm.push(ind);
            TypeNodeInd::new(self.revm.len() - 1)
        }))
    }
}

/// Maps interface node indices to the newly created core nodes.
struct Loader<'a>(&'a [TypeNodeInd]);
impl NodeMap for Loader<'_> {
    fn map(&mut self, ind: TypeNodeInd) -> Result<TypeNodeInd, ICE> {
        self.0.get(ind.i()).copied().ok_or_else(ice)
    }
}

trait NodeMap {
    fn map(&mut self, ind: TypeNodeInd) -> Result<TypeNodeInd, ICE>;

    // TOP and BOT have no corresponding node and are left as is.
    fn v(&mut self, v: Value) -> Result<Value, ICE> {
        Ok(if v == BOT { v } else { Value(self.map(v.0)?) })
    }
    fn u(&mut self, u: Use) -> Result<Use, ICE> {
        Ok(if u == TOP { u } else { Use(self.map(u.0)?) })
    }
}

fn map_vparams(m: &mut impl NodeMap, params: &ConstructorAppParams<Value>) -> Result<ConstructorAppParams<Value>, ICE> {
    let mut new = Vec::with_capacity(params.0.len());
    for &(p1, p2) in params.0.iter() {
        new.push((p1.map(|v| m.v(v)).transpose()?, p2.map(|u| m.u(u)).transpose()?));
    }
    Ok(ConstructorAppParams::new(new))
}

fn map_uparams(m: &mut impl NodeMap, params: &ConstructorAppParams<Use>) -> Result<ConstructorAppParams<Use>, ICE> {
    let mut new = Vec::with_capacity(params.0.len());
    for &(p1, p2) in params.0.iter() {
        new.push((p1.map(|u| m.u(u)).transpose()?, p2.map(|v| m.v(v)).transpose()?));
    }
    Ok(ConstructorAppParams::new(new))
}

fn map_vhead(m: &mut impl NodeMap, head: &VTypeHead) -> Result<VTypeHead, ICE> {
    use VTypeHead::*;
    Ok(match head {
        VCaseUnion(cases) => VCaseUnion(cases.iter().map(|&v| m.v(v)).collect::<Result<_, _>>()?),
        VTop => VTop,
        VFunc { arg, ret, prop } => VFunc {
            arg: m.u(*arg)?,
            ret: m.v(*ret)?,
            prop: *prop,
        },
        VObj { fields, aliases } => {
            let mut new_fields = HashMap::with_capacity(fields.len());
            for (&name, &(v, u, span)) in fields.iter() {
                new_fields.insert(name, (m.v(v)?, u.map(|u| m.u(u)).transpose()?, span));
            }

            let mut new_aliases = HashMap::with_capacity(aliases.len());
            for (&name, binding) in aliases.iter() {
                let binding = match binding {
                    TypeBinding::Con(ind) => TypeBinding::Con(*ind),
                    TypeBinding::Types((v, u), kind) => TypeBinding::Types((m.v(*v)?, m.u(*u)?), kind.clone()),
                };
                new_aliases.insert(name, binding);
            }

            VObj {
                fields: new_fields,
                aliases: new_aliases,
            }
        }
        VCase { case: (tag, v) } => VCase { case: (*tag, m.v(*v)?) },
        VConstructorApplication(data) => VConstructorApplication(ConstructorAppData {
            tycon: m.v(data.tycon)?,
            kind: data.kind.clone(),
            params: map_vparams(m, &data.params)?,
        }),
        VTypeConstructor(data) => VTypeConstructor(data.clone()),
        // Ephemeral poly types only exist in the types compared by subsumption checks.
        VEphemeralPoly(..) => return Err(ice()),
    })
}

fn map_uhead(m: &mut impl NodeMap, head: &UTypeHead) -> Result<UTypeHead, ICE> {
    use UTypeHead::*;
    Ok(match head {
        UBot => UBot,
        UFunc { arg, ret, prop } => UFunc {
            arg: m.v(*arg)?,
            ret: m.u(*ret)?,
            prop: *prop,
        },
        UObj { fields } => {
            let mut new_fields = Vec::with_capacity(fields.len());
            for &(name, (u, v, span)) in fields.iter() {
                new_fields.push((name, (m.u(u)?, v.map(|v| m.v(v)).transpose()?, span)));
            }
            UObj { fields: new_fields }
        }
        UCase(data) => {
            // Wildcards are only created by match patterns, not type annotations.
            if !data.case_wildcards.is_empty() || data.wildcard.is_some() {
                return Err(ice());
            }

            let mut new = data.clone();
            for u in new.cases.values_mut() {
                *u = m.u(*u)?;
            }
            UCase(new)
        }
        UConstructorApplication(data) => UConstructorApplication(ConstructorAppData {
            tycon: m.u(data.tycon)?,
            kind: data.kind.clone(),
            params: map_uparams(m, &data.params)?,
        }),
        UTypeConstructor(data) => UTypeConstructor(data.clone()),
        // Intersections are only created by match patterns and filters by unification.
        UIntersection(..) | UFilterOutConstructors(..) => return Err(ice()),
        // Ephemeral poly types only exist in the types compared by subsumption checks.
        UEphemeralPoly(..) => return Err(ice()),
    })
}
