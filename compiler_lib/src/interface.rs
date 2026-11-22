// Copyright (c) 2026 Robert Grosse. All rights reserved.
use std::collections::HashMap;
use std::iter::zip;

use crate::ast::ImportId;
use crate::ast::Kind;
use crate::ast::StringId;
use crate::coercion::*;
use crate::core::*;
use crate::spans::*;
use crate::spines::SpineStructureKey;
use crate::typeck::TypeBinding;
use crate::types::*;
use crate::unwindmap::UnwindMap;

/// The externally visible type of a module file, which is all that importers of the file can see.
///
/// This is a self-contained copy of the type graph reachable from the exported value. Nodes refer
/// to each other via indices into the nodes list rather than nodes in the TypeCheckerCore, and
/// likewise, type constructors are referred to via indices into the tycons list.
/// Since export types are fully annotated, there are no inference variables, and hence the
/// flow edges between nodes don't matter and don't need to be copied.
pub struct Interface {
    /// The types defined by this module, i.e. the abstract types of its export.
    own_tycons: Vec<OwnTyCon>,
    tycons: Vec<TyConRef>,
    nodes: Vec<InterfaceNode>,
    root: Value,
}

enum InterfaceNode {
    Value(VTypeHead, Span),
    Use(UTypeHead, Span),
}

struct OwnTyCon {
    name: DottedName,
    span: Span,
    kind: Kind,
    unwrap_coercion: Option<Coercion<Value>>,
    wrap_coercion: Option<Coercion<Use>>,
}

enum TyConRef {
    /// Builtin types have the same index in every TypeCheckerCore.
    Builtin(TyConDefInd),
    /// Type defined by the given module (possibly this one), with index into its own_tycons.
    Custom(ImportId, usize),
    /// Spine constructors are deduplicated by structure, so we just need to recreate them.
    Spine(SpineStructureKey, Kind),
}

impl Interface {
    pub fn extract(core: &TypeCheckerCore, strings: &lasso::Rodeo, id: ImportId, root: Value) -> Result<Self, ICE> {
        let mut m = Extractor::new(core, strings, id);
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

        Ok(Self {
            own_tycons: m.own_tycons,
            tycons: m.tycons,
            nodes,
            root,
        })
    }
}

pub struct LoadedModule {
    root: Value,
    /// The tycons created for the module's own_tycons.
    tycons: Vec<TyConDefInd>,
}
pub type LoadedModules = UnwindMap<ImportId, LoadedModule>;

/// Returns the exported type of the given module in core, loading it (and the modules whose types
/// it references) if it hasn't already been loaded. Each module is loaded only once per core so
/// that its abstract types have a single identity, no matter which path they are imported through.
pub fn load_module(
    core: &mut TypeCheckerCore,
    interfaces: &HashMap<ImportId, Interface>,
    loaded: &mut LoadedModules,
    id: ImportId,
) -> Result<Value, ICE> {
    if let Some(m) = loaded.get(&id) {
        return Ok(m.root);
    }

    let iface = interfaces.get(&id).ok_or_else(ice)?;

    let own: Vec<_> = iface
        .own_tycons
        .iter()
        .enumerate()
        .map(|(i, t)| {
            // Imported types are in scope everywhere, so they use the minimum scope level.
            let mut def = CustomTyConDef::new(t.name, t.span, ScopeLvl::MIN, t.kind.clone());
            def.imported_from = Some((id, i));
            core.tycons.add(TyConDef::Custom(def))
        })
        .collect();

    let mut tycons = Vec::with_capacity(iface.tycons.len());
    for r in iface.tycons.iter() {
        tycons.push(match r {
            TyConRef::Builtin(ind) => *ind,
            TyConRef::Custom(owner, i) => {
                let owner_tycons = if *owner == id {
                    &own
                } else {
                    // Types defined by other modules require loading those modules first.
                    load_module(core, interfaces, loaded, *owner)?;
                    &loaded.get(owner).ok_or_else(ice)?.tycons
                };
                *owner_tycons.get(*i).ok_or_else(ice)?
            }
            TyConRef::Spine(key, kind) => core.tycons.add_polymorphic(key.clone(), kind),
        });
    }

    // First create placeholders for every node, since nodes can refer to each other cyclically.
    let inds: Vec<_> = iface
        .nodes
        .iter()
        .map(|node| match node {
            InterfaceNode::Value(..) => core.val_placeholder().0,
            InterfaceNode::Use(..) => core.use_placeholder().0,
        })
        .collect();

    let mut m = Loader {
        nodes: &inds,
        tycons: &tycons,
    };
    for (node, &ind) in zip(&iface.nodes, &inds) {
        match node {
            InterfaceNode::Value(head, span) => core.set_val(Value(ind), map_vhead(&mut m, head)?, *span)?,
            InterfaceNode::Use(head, span) => core.set_use(Use(ind), map_uhead(&mut m, head)?, *span)?,
        }
    }

    for (&ind, t) in zip(&own, &iface.own_tycons) {
        if let Some(c) = &t.unwrap_coercion {
            core.tycons.set_unwrap_coercion(ind, map_unwrap_coercion(&mut m, c)?)?;
        }
        if let Some(c) = &t.wrap_coercion {
            core.tycons.set_wrap_coercion(ind, map_wrap_coercion(&mut m, c)?)?;
        }
    }

    let root = m.v(iface.root)?;
    loaded.insert(id, LoadedModule { root, tycons: own });
    Ok(root)
}

/// Maps core node and tycon indices to interface indices, recording the nodes to copy.
struct Extractor<'a> {
    core: &'a TypeCheckerCore,
    strings: &'a lasso::Rodeo,
    id: ImportId,

    m: HashMap<TypeNodeInd, TypeNodeInd>,
    revm: Vec<TypeNodeInd>, // values of m index into this table and return the original (core) node index

    tycon_m: HashMap<TyConDefInd, TyConDefInd>,
    tycons: Vec<TyConRef>,
    own_tycons: Vec<OwnTyCon>,
}
impl<'a> Extractor<'a> {
    fn new(core: &'a TypeCheckerCore, strings: &'a lasso::Rodeo, id: ImportId) -> Self {
        Self {
            core,
            strings,
            id,
            m: HashMap::new(),
            revm: Vec::new(),
            tycon_m: HashMap::new(),
            tycons: Vec::new(),
            own_tycons: Vec::new(),
        }
    }
}
impl NodeMap for Extractor<'_> {
    fn map(&mut self, ind: TypeNodeInd) -> Result<TypeNodeInd, ICE> {
        Ok(*self.m.entry(ind).or_insert_with(|| {
            self.revm.push(ind);
            TypeNodeInd::new(self.revm.len() - 1)
        }))
    }

    fn sort_names(&self, names: &mut [StringId]) {
        names.sort_by_key(|name| self.strings.resolve(name));
    }

    fn tycon(&mut self, ind: TyConDefInd) -> Result<TyConDefInd, ICE> {
        if let Some(&i) = self.tycon_m.get(&ind) {
            return Ok(i);
        }

        let r = match self.core.tycons.get(ind) {
            TyConDef::Builtin(..) => TyConRef::Builtin(ind),
            TyConDef::Polymorphic(kind, key) => TyConRef::Spine(key.clone(), kind.clone()),
            TyConDef::Custom(def) => {
                if let Some((owner, i)) = def.imported_from {
                    TyConRef::Custom(owner, i)
                } else {
                    // Since export types can't refer to local types, this must be one of the
                    // export's abstract types, and hence is part of this module's interface.
                    // Coercions only contain nodes, not tycons, so mapping them can't recurse here.
                    let own = OwnTyCon {
                        name: def.name,
                        span: def.span,
                        kind: def.kind.clone(),
                        unwrap_coercion: def
                            .unwrap_coercion
                            .as_deref()
                            .map(|c| map_unwrap_coercion(self, c))
                            .transpose()?,
                        wrap_coercion: def.wrap_coercion.as_deref().map(|c| map_wrap_coercion(self, c)).transpose()?,
                    };
                    self.own_tycons.push(own);
                    TyConRef::Custom(self.id, self.own_tycons.len() - 1)
                }
            }
        };

        let i = TyConDefInd::new(self.tycons.len());
        self.tycons.push(r);
        self.tycon_m.insert(ind, i);
        Ok(i)
    }
}

/// Maps interface indices to the newly created core nodes and tycons.
struct Loader<'a> {
    nodes: &'a [TypeNodeInd],
    tycons: &'a [TyConDefInd],
}
impl NodeMap for Loader<'_> {
    fn map(&mut self, ind: TypeNodeInd) -> Result<TypeNodeInd, ICE> {
        self.nodes.get(ind.i()).copied().ok_or_else(ice)
    }

    fn tycon(&mut self, ind: TyConDefInd) -> Result<TyConDefInd, ICE> {
        self.tycons.get(ind.i()).copied().ok_or_else(ice)
    }
}

trait NodeMap {
    fn map(&mut self, ind: TypeNodeInd) -> Result<TypeNodeInd, ICE>;
    fn tycon(&mut self, ind: TyConDefInd) -> Result<TyConDefInd, ICE>;

    /// Orders the names of map-stored children (record fields and aliases, case tags) before
    /// they are mapped. For the Extractor, mapping order determines the interface's node and
    /// tycon numbering, so it sorts them to avoid depending on hash iteration order. Sorts by the
    /// resolved string rather than the StringId to match the order used for templates (see
    /// sort_and_dedup). The Loader's mapping is a pure lookup, so it can leave them as is.
    fn sort_names(&self, _names: &mut [StringId]) {}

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

fn map_con_data(m: &mut impl NodeMap, data: &ConstructorData) -> Result<ConstructorData, ICE> {
    // Spine templates don't contain any nodes or tycons, so they can be shared.
    let mut data = data.clone();
    data.category = m.tycon(data.category)?;
    Ok(data)
}

fn map_spine_coercion(m: &mut impl NodeMap, c: &SpineCoercion) -> Result<SpineCoercion, ICE> {
    Ok(SpineCoercion {
        param_mapping: c.param_mapping.clone(),
        tree: c.tree.clone(),
        spine_params: map_vparams(m, &c.spine_params)?,
    })
}

fn map_unwrap_coercion(m: &mut impl NodeMap, c: &Coercion<Value>) -> Result<Coercion<Value>, ICE> {
    let coercion = match &c.coercion {
        CoercionType::Spine(s) => CoercionType::Spine(map_spine_coercion(m, s)?),
        CoercionType::Direct(v) => CoercionType::Direct(m.v(*v)?),
    };
    Ok(Coercion {
        coercion,
        target_category: c.target_category,
    })
}

fn map_wrap_coercion(m: &mut impl NodeMap, c: &Coercion<Use>) -> Result<Coercion<Use>, ICE> {
    let coercion = match &c.coercion {
        CoercionType::Spine(s) => CoercionType::Spine(map_spine_coercion(m, s)?),
        CoercionType::Direct(u) => CoercionType::Direct(m.u(*u)?),
    };
    Ok(Coercion {
        coercion,
        target_category: c.target_category,
    })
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
            let mut names: Vec<_> = fields.keys().copied().collect();
            m.sort_names(&mut names);
            let mut new_fields = HashMap::with_capacity(fields.len());
            for name in names {
                let &(v, u, span) = fields.get(&name).ok_or_else(ice)?;
                new_fields.insert(name, (m.v(v)?, u.map(|u| m.u(u)).transpose()?, span));
            }

            let mut names: Vec<_> = aliases.keys().copied().collect();
            m.sort_names(&mut names);
            let mut new_aliases = HashMap::with_capacity(aliases.len());
            for name in names {
                let binding = aliases.get(&name).ok_or_else(ice)?;
                let binding = match binding {
                    TypeBinding::Con(ind) => TypeBinding::Con(m.tycon(*ind)?),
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
        VTypeConstructor(data) => VTypeConstructor(map_con_data(m, data)?),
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

            let mut names: Vec<_> = data.cases.keys().copied().collect();
            m.sort_names(&mut names);
            let mut new = data.clone();
            for name in names {
                let u = new.cases.get_mut(&name).ok_or_else(ice)?;
                *u = m.u(*u)?;
            }
            UCase(new)
        }
        UConstructorApplication(data) => UConstructorApplication(ConstructorAppData {
            tycon: m.u(data.tycon)?,
            kind: data.kind.clone(),
            params: map_uparams(m, &data.params)?,
        }),
        UTypeConstructor(data) => UTypeConstructor(map_con_data(m, data)?),
        // Intersections are only created by match patterns and filters by unification.
        UIntersection(..) | UFilterOutConstructors(..) => return Err(ice()),
        // Ephemeral poly types only exist in the types compared by subsumption checks.
        UEphemeralPoly(..) => return Err(ice()),
    })
}
