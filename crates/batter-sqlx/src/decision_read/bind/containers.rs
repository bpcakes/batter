//! Single-level `Option<T>` and one-dimensional PostgreSQL array container
//! bindings for [`super::PgDecisionBind`].

use super::{
    CheckedBind, EncodedArguments, PgDecisionBind,
    private::{ArrayElement, NonOptional, ScalarElement, SealToken, Sealed},
};
use sqlx::error::BoxDynError;

impl<S: ScalarElement> ArrayElement for S {
    type StaticElem = S::StaticElem;
    fn encode_arr(s: Option<&[Self]>, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        S::encode_arr(s, args)
    }
    fn dismantle_slice(items: &mut [Self]) {
        S::dismantle_slice(items);
    }
}
impl<S: ScalarElement> ArrayElement for Option<S> {
    type StaticElem = Option<S::StaticElem>;
    fn encode_arr(s: Option<&[Self]>, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        S::encode_opt_elem_arr(s, args)
    }
    fn dismantle_slice(items: &mut [Self]) {
        S::dismantle_opt_slice(items);
    }
}

impl<T: NonOptional> Sealed for Option<T> {
    fn encode_oid_bound(&self, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        T::encode_opt_ref(self.as_ref(), args)
    }
    fn dismantle_owned(&mut self, token: SealToken) {
        if let Some(value) = self {
            value.dismantle_owned(token);
        }
    }
}
impl<T: NonOptional> PgDecisionBind for Option<T> {}
impl<T: NonOptional + CheckedBind> CheckedBind for Option<T> {
    type StaticWitness = Option<T::StaticWitness>;
}
impl<T: NonOptional> Sealed for &Option<T> {
    fn encode_oid_bound(&self, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        T::encode_opt_ref(self.as_ref(), args)
    }
}
impl<T: NonOptional> PgDecisionBind for &Option<T> {}
impl<T: NonOptional + CheckedBind> CheckedBind for &Option<T> {
    type StaticWitness = &'static Option<T::StaticWitness>;
}

impl<E: ArrayElement> Sealed for &[E] {
    fn encode_oid_bound(&self, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        E::encode_arr(Some(*self), args)
    }
}
impl<E: ArrayElement> PgDecisionBind for &[E] {}
impl<E: ArrayElement> CheckedBind for &[E] {
    type StaticWitness = &'static [E::StaticElem];
}
impl<E: ArrayElement> NonOptional for &[E] {
    fn encode_opt_ref(v: Option<&Self>, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v.copied(), args)
    }
}
impl<E: ArrayElement> Sealed for &&[E] {
    fn encode_oid_bound(&self, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        E::encode_arr(Some(**self), args)
    }
}
impl<E: ArrayElement> PgDecisionBind for &&[E] {}
impl<E: ArrayElement> CheckedBind for &&[E] {
    type StaticWitness = &'static &'static [E::StaticElem];
}
impl<E: ArrayElement> NonOptional for &&[E] {
    fn encode_opt_ref(v: Option<&Self>, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v.copied().copied(), args)
    }
}

impl<E: ArrayElement> Sealed for Vec<E> {
    fn encode_oid_bound(&self, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        E::encode_arr(Some(self.as_slice()), args)
    }
    fn dismantle_owned(&mut self, _token: SealToken) {
        E::dismantle_slice(self.as_mut_slice());
    }
}
impl<E: ArrayElement> PgDecisionBind for Vec<E> {}
impl<E: ArrayElement> CheckedBind for Vec<E> {
    type StaticWitness = Vec<E::StaticElem>;
}
impl<E: ArrayElement> NonOptional for Vec<E> {
    fn encode_opt_ref(v: Option<&Self>, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v.map(Vec::as_slice), args)
    }
}
impl<E: ArrayElement> Sealed for &Vec<E> {
    fn encode_oid_bound(&self, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        E::encode_arr(Some(self.as_slice()), args)
    }
}
impl<E: ArrayElement> PgDecisionBind for &Vec<E> {}
impl<E: ArrayElement> CheckedBind for &Vec<E> {
    type StaticWitness = &'static Vec<E::StaticElem>;
}
impl<E: ArrayElement> NonOptional for &Vec<E> {
    fn encode_opt_ref(v: Option<&Self>, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v.copied().map(Vec::as_slice), args)
    }
}

impl<E: ArrayElement, const N: usize> Sealed for [E; N] {
    fn encode_oid_bound(&self, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        E::encode_arr(Some(self.as_slice()), args)
    }
    fn dismantle_owned(&mut self, _token: SealToken) {
        E::dismantle_slice(self.as_mut_slice());
    }
}
impl<E: ArrayElement, const N: usize> PgDecisionBind for [E; N] {}
impl<E: ArrayElement, const N: usize> CheckedBind for [E; N] {
    type StaticWitness = [E::StaticElem; N];
}
impl<E: ArrayElement, const N: usize> NonOptional for [E; N] {
    fn encode_opt_ref(v: Option<&Self>, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v.map(<[E; N]>::as_slice), args)
    }
}
impl<E: ArrayElement, const N: usize> Sealed for &[E; N] {
    fn encode_oid_bound(&self, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        E::encode_arr(Some(self.as_slice()), args)
    }
}
impl<E: ArrayElement, const N: usize> PgDecisionBind for &[E; N] {}
impl<E: ArrayElement, const N: usize> CheckedBind for &[E; N] {
    type StaticWitness = &'static [E::StaticElem; N];
}
impl<E: ArrayElement, const N: usize> NonOptional for &[E; N] {
    fn encode_opt_ref(v: Option<&Self>, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v.copied().map(<[E; N]>::as_slice), args)
    }
}
