//! Single-level `Option<T>` and one-dimensional PostgreSQL array container
//! bindings for [`super::PgDecisionBind`].

use super::{
    PgDecisionBind,
    private::{ArrayElement, NonOptional, ScalarElement, Sealed},
};
use sqlx::{error::BoxDynError, postgres::PgArguments};

impl<S: ScalarElement> ArrayElement for S {
    fn encode_arr(s: Option<&[Self]>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        S::encode_arr(s, args)
    }
    fn dismantle_slice(items: &mut [Self]) {
        S::dismantle_slice(items);
    }
}
impl<S: ScalarElement> ArrayElement for Option<S> {
    fn encode_arr(s: Option<&[Self]>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        S::encode_opt_elem_arr(s, args)
    }
    fn dismantle_slice(items: &mut [Self]) {
        S::dismantle_opt_slice(items);
    }
}

impl<T: NonOptional> Sealed for Option<T> {
    fn encode_oid_bound(self, args: &mut PgArguments) -> Result<(), BoxDynError> {
        T::encode_opt(self, args)
    }
    fn discard_owned(self) {
        T::discard_opt(self);
    }
}
impl<T: NonOptional> PgDecisionBind for Option<T> {}
impl<T: NonOptional> Sealed for &Option<T> {
    fn encode_oid_bound(self, args: &mut PgArguments) -> Result<(), BoxDynError> {
        T::encode_opt_ref(self.as_ref(), args)
    }
}
impl<T: NonOptional> PgDecisionBind for &Option<T> {}

impl<E: ArrayElement> Sealed for &[E] {
    fn encode_oid_bound(self, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(Some(self), args)
    }
}
impl<E: ArrayElement> PgDecisionBind for &[E] {}
impl<E: ArrayElement> NonOptional for &[E] {
    fn encode_opt(v: Option<Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v, args)
    }
    fn encode_opt_ref(v: Option<&Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v.copied(), args)
    }
}
impl<E: ArrayElement> Sealed for &&[E] {
    fn encode_oid_bound(self, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(Some(self), args)
    }
}
impl<E: ArrayElement> PgDecisionBind for &&[E] {}
impl<E: ArrayElement> NonOptional for &&[E] {
    fn encode_opt(v: Option<Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v.copied(), args)
    }
    fn encode_opt_ref(v: Option<&Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v.copied().copied(), args)
    }
}

impl<E: ArrayElement> Sealed for Vec<E> {
    fn encode_oid_bound(mut self, args: &mut PgArguments) -> Result<(), BoxDynError> {
        let result = E::encode_arr(Some(self.as_slice()), args);
        E::dismantle_slice(self.as_mut_slice());
        result
    }
    fn discard_owned(mut self) {
        E::dismantle_slice(self.as_mut_slice());
    }
}
impl<E: ArrayElement> PgDecisionBind for Vec<E> {}
impl<E: ArrayElement> NonOptional for Vec<E> {
    fn encode_opt(mut v: Option<Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        let result = E::encode_arr(v.as_deref(), args);
        if let Some(items) = &mut v {
            E::dismantle_slice(items.as_mut_slice());
        }
        result
    }
    fn encode_opt_ref(v: Option<&Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v.map(Vec::as_slice), args)
    }
    fn discard_opt(mut v: Option<Self>) {
        if let Some(items) = &mut v {
            E::dismantle_slice(items.as_mut_slice());
        }
    }
}
impl<E: ArrayElement> Sealed for &Vec<E> {
    fn encode_oid_bound(self, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(Some(self.as_slice()), args)
    }
}
impl<E: ArrayElement> PgDecisionBind for &Vec<E> {}
impl<E: ArrayElement> NonOptional for &Vec<E> {
    fn encode_opt(v: Option<Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v.map(Vec::as_slice), args)
    }
    fn encode_opt_ref(v: Option<&Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v.copied().map(Vec::as_slice), args)
    }
}

impl<E: ArrayElement, const N: usize> Sealed for [E; N] {
    fn encode_oid_bound(mut self, args: &mut PgArguments) -> Result<(), BoxDynError> {
        let result = E::encode_arr(Some(self.as_slice()), args);
        E::dismantle_slice(self.as_mut_slice());
        result
    }
    fn discard_owned(mut self) {
        E::dismantle_slice(self.as_mut_slice());
    }
}
impl<E: ArrayElement, const N: usize> PgDecisionBind for [E; N] {}
impl<E: ArrayElement, const N: usize> NonOptional for [E; N] {
    fn encode_opt(mut v: Option<Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        let result = E::encode_arr(v.as_ref().map(<[E; N]>::as_slice), args);
        if let Some(items) = &mut v {
            E::dismantle_slice(items.as_mut_slice());
        }
        result
    }
    fn encode_opt_ref(v: Option<&Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v.map(<[E; N]>::as_slice), args)
    }
    fn discard_opt(mut v: Option<Self>) {
        if let Some(items) = &mut v {
            E::dismantle_slice(items.as_mut_slice());
        }
    }
}
impl<E: ArrayElement, const N: usize> Sealed for &[E; N] {
    fn encode_oid_bound(self, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(Some(self.as_slice()), args)
    }
}
impl<E: ArrayElement, const N: usize> PgDecisionBind for &[E; N] {}
impl<E: ArrayElement, const N: usize> NonOptional for &[E; N] {
    fn encode_opt(v: Option<Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v.map(<[E; N]>::as_slice), args)
    }
    fn encode_opt_ref(v: Option<&Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v.copied().map(<[E; N]>::as_slice), args)
    }
}
