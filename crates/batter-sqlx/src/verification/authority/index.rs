use super::super::policy::{Identifier, PublicObject, QualifiedName, RoutineSignature};
use super::privileges::routine_signature_matches;
use super::{
    CatalogSnapshot, ParameterIndex, RelationObject, RoutineObject, SchemaObject, TypeName,
    TypeObject,
};
use std::collections::HashMap;

/// The snapshot's objects by name. Each declared object is looked up here, so
/// the work grows with the catalog plus the policy, not with their product.
pub(super) struct CatalogIndex<'a> {
    relations: HashMap<(&'a str, &'a str), &'a RelationObject>,
    schemas: HashMap<&'a str, &'a SchemaObject>,
    types: HashMap<(&'a str, &'a str), &'a TypeObject>,
    routines: HashMap<(&'a str, &'a str), Vec<&'a RoutineObject>>,
    type_names: &'a HashMap<i64, TypeName>,
}

impl<'a> CatalogIndex<'a> {
    pub(super) fn new(snapshot: &'a CatalogSnapshot) -> Self {
        let mut routines: HashMap<_, Vec<_>> = HashMap::new();
        for object in &snapshot.routines {
            routines
                .entry((object.schema.as_str(), object.name.as_str()))
                .or_default()
                .push(object);
        }
        Self {
            relations: snapshot
                .relations
                .iter()
                .map(|object| ((object.schema.as_str(), object.name.as_str()), object))
                .collect(),
            schemas: snapshot
                .schemas
                .iter()
                .map(|object| (object.name.as_str(), object))
                .collect(),
            types: snapshot
                .types
                .iter()
                .map(|object| ((object.schema.as_str(), object.name.as_str()), object))
                .collect(),
            routines,
            type_names: &snapshot.type_names,
        }
    }

    pub(super) fn relation(&self, name: &QualifiedName) -> Option<&'a RelationObject> {
        self.pg_class(name).filter(|object| object.kind != "S")
    }

    pub(super) fn sequence(&self, name: &QualifiedName) -> Option<&'a RelationObject> {
        self.pg_class(name).filter(|object| object.kind == "S")
    }

    fn pg_class(&self, name: &QualifiedName) -> Option<&'a RelationObject> {
        self.relations.get(&(name.schema(), name.name())).copied()
    }

    pub(super) fn schema(&self, name: &Identifier) -> Option<&'a SchemaObject> {
        self.schemas.get(name.as_str()).copied()
    }

    pub(super) fn type_object(&self, name: &QualifiedName) -> Option<&'a TypeObject> {
        self.types.get(&(name.schema(), name.name())).copied()
    }

    pub(super) fn routine(&self, signature: &RoutineSignature) -> Option<&'a RoutineObject> {
        self.routines
            .get(&(signature.schema(), signature.name()))?
            .iter()
            .copied()
            .find(|object| routine_signature_matches(signature, object, self.type_names))
    }

    pub(super) fn contains(&self, parameters: &ParameterIndex<'_>, object: &PublicObject) -> bool {
        match object {
            PublicObject::Relation(name) => self.relation(name).is_some(),
            PublicObject::Column(name, column) => self.relation(name).is_some_and(|relation| {
                relation
                    .columns
                    .iter()
                    .any(|candidate| candidate.name == column.as_str())
            }),
            PublicObject::Sequence(name) => self.sequence(name).is_some(),
            PublicObject::Schema(name) => self.schema(name).is_some(),
            PublicObject::Routine(signature) => self.routine(signature).is_some(),
            PublicObject::Type(name) => self.type_object(name).is_some(),
            PublicObject::Parameter(name) => parameters
                .get(name.as_str())
                .is_some_and(|candidate| candidate.exists),
            PublicObject::Database => true,
        }
    }
}
