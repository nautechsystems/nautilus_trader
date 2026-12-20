//! Generates binding metadata records in `inventory::submit!` blocks.
//!
//! Code generation will take three steps:
//!
//! 1. Parse input [proc_macro2::TokenStream] into corresponding syntax tree component in [syn],
//!    - e.g. [ItemStruct] for `#[pyclass]`, [ItemImpl] for `#[pymethods]`, and so on.
//! 2. Convert syntax tree components into `*Info` struct using [TryInto].
//!    - e.g. [PyClassInfo] is converted from [ItemStruct], [PyMethodsInfo] is converted from [ItemImpl], and so on.
//! 3. Generate token streams using implementation of [quote::ToTokens] trait for `*Info` structs.
//!    - [quote::quote!] macro uses this trait.

mod arg;
mod attr;
mod member;
mod method;
mod parameter;
mod pyclass;
mod pyclass_complex_enum;
mod pyclass_enum;
mod pyfunction;
mod pymethods;
mod renaming;
mod signature;
mod stub_type;
mod util;
mod variant;

use arg::*;
use attr::*;
use member::*;
use method::*;
use proc_macro2::TokenStream as TokenStream2;
use pyclass::*;
use pyclass_complex_enum::*;
use pyclass_enum::*;
use pymethods::*;
use quote::quote;
use renaming::*;
use signature::*;
use stub_type::*;
use syn::{ItemEnum, ItemFn, ItemImpl, ItemStruct, Result, parse2};
use util::*;

pub fn pyclass(attr: TokenStream2, item: TokenStream2) -> Result<TokenStream2> {
    let attr = parse2::<attr::PyClassAttr>(attr)?;
    let mut item_struct = parse2::<ItemStruct>(item)?;
    let inner = PyClassInfo::from_item_with_attr(item_struct.clone(), &attr)?;
    pyclass::prune_attrs(&mut item_struct);

    if attr.skip_stub_type {
        Ok(quote! {
            #item_struct
            pyo3_stub_gen::inventory::submit! {
                #inner
            }
        })
    } else {
        let derive_stub_type = StubType::from(&inner);
        Ok(quote! {
            #item_struct
            #derive_stub_type
            pyo3_stub_gen::inventory::submit! {
                #inner
            }
        })
    }
}

pub fn pyclass_enum(attr: TokenStream2, item: TokenStream2) -> Result<TokenStream2> {
    let attr = parse2::<attr::PyClassAttr>(attr)?;
    let inner = PyEnumInfo::from_item_with_attr(parse2::<ItemEnum>(item.clone())?, &attr)?;
    if attr.skip_stub_type {
        Ok(quote! {
            #item
            pyo3_stub_gen::inventory::submit! {
                #inner
            }
        })
    } else {
        let derive_stub_type = StubType::from(&inner);
        Ok(quote! {
            #item
            #derive_stub_type
            pyo3_stub_gen::inventory::submit! {
                #inner
            }
        })
    }
}

pub fn pyclass_complex_enum(attr: TokenStream2, item: TokenStream2) -> Result<TokenStream2> {
    let attr = parse2::<attr::PyClassAttr>(attr)?;
    let inner = PyComplexEnumInfo::from_item_with_attr(parse2::<ItemEnum>(item.clone())?, &attr)?;
    if attr.skip_stub_type {
        Ok(quote! {
            #item
            pyo3_stub_gen::inventory::submit! {
                #inner
            }
        })
    } else {
        let derive_stub_type = StubType::from(&inner);
        Ok(quote! {
            #item
            #derive_stub_type
            pyo3_stub_gen::inventory::submit! {
                #inner
            }
        })
    }
}

pub fn pymethods(item: TokenStream2) -> Result<TokenStream2> {
    let mut item_impl = parse2::<ItemImpl>(item)?;
    let inner = PyMethodsInfo::try_from(item_impl.clone())?;
    pymethods::prune_attrs(&mut item_impl);
    Ok(quote! {
        #item_impl
        #[automatically_derived]
        pyo3_stub_gen::inventory::submit! {
            #inner
        }
    })
}

pub fn pyfunction(attr: TokenStream2, item: TokenStream2) -> Result<TokenStream2> {
    let mut item_fn = parse2::<ItemFn>(item)?;
    let attr = parse2::<pyfunction::PyFunctionAttr>(attr)?;
    let info = pyfunction::PyFunctionInfo::from_item(&item_fn, attr)?;
    pyfunction::prune_attrs(&mut item_fn);

    Ok(quote! {
        #[automatically_derived]
        pyo3_stub_gen::inventory::submit! {
            #info
        }
        #item_fn
    })
}

pub fn prune_gen_stub(item: TokenStream2) -> Result<TokenStream2> {
    fn prune_attrs<T: syn::parse::Parse + quote::ToTokens>(
        item: &TokenStream2,
        fn_prune_attrs: fn(&mut T),
    ) -> Result<TokenStream2> {
        parse2::<T>(item.clone()).map(|mut item| {
            fn_prune_attrs(&mut item);
            quote! { #item }
        })
    }
    prune_attrs::<ItemStruct>(&item, pyclass::prune_attrs)
        .or_else(|_| prune_attrs::<ItemImpl>(&item, pymethods::prune_attrs))
        .or_else(|_| prune_attrs::<ItemFn>(&item, pyfunction::prune_attrs))
}

#[cfg(test)]
mod tests {
    use quote::quote;

    use super::*;

    fn format_tokens(tokens: TokenStream2) -> String {
        let formatted = prettyplease::unparse(&syn::parse_file(&tokens.to_string()).unwrap());
        formatted.trim().to_string()
    }

    #[test]
    fn test_regular_function_no_overload() {
        let attr = quote! {};

        let item = quote! {
            #[pyfunction]
            pub fn regular_function(x: i32) -> i32 {
                x + 1
            }
        };

        let result = pyfunction(attr, item).unwrap();
        let formatted = format_tokens(result);

        assert_eq!(
            formatted,
            include_str!(
                "snapshots/pyo3_stub_gen_derive__gen_stub__tests__regular_function_no_overload.snap"
            )
            .trim_end(),
        );
    }

    #[test]
    fn test_function_with_enum_default_value() {
        // Test a function with enum default value in signature
        // This should generate source_module from the enum type for module qualification
        let attr = quote! {};

        let item = quote! {
            #[pyfunction(signature = (c = MyEnum::Value1))]
            pub fn function_with_enum_default(c: MyEnum) -> MyEnum {
                c
            }
        };

        let result = pyfunction(attr, item).unwrap();
        let formatted = format_tokens(result);

        assert_eq!(
            formatted,
            include_str!("snapshots/pyo3_stub_gen_derive__gen_stub__tests__function_with_enum_default_value.snap").trim_end(),
        );
    }

    #[test]
    fn test_function_with_literal_default_value() {
        // Test a function with literal default value (None, True, False, numbers)
        // These should NOT have source_module (P1 fix)
        let attr = quote! {};

        let item = quote! {
            #[pyfunction(signature = (a = None, b = true, c = 42))]
            pub fn function_with_literal_defaults(
                a: Option<i32>,
                b: bool,
                c: i32
            ) -> i32 {
                c
            }
        };

        let result = pyfunction(attr, item).unwrap();
        let formatted = format_tokens(result);

        assert_eq!(
            formatted,
            include_str!("snapshots/pyo3_stub_gen_derive__gen_stub__tests__function_with_literal_default_value.snap").trim_end(),
        );
    }

    #[test]
    fn test_function_rejects_invalid_signature_argument() {
        let item = quote! {
            #[pyfunction(signature = (42))]
            fn invalid_signature(x: i32) {}
        };

        let error = pyfunction(quote! {}, item).unwrap_err();

        assert_eq!(error.to_string(), "expected a parameter name, `/`, or `*`");
    }

    #[test]
    fn test_function_rejects_empty_type_ignore() {
        let item = quote! {
            #[pyfunction]
            #[gen_stub(type_ignore = [])]
            fn invalid_type_ignore() {}
        };

        let error = pyfunction(quote! {}, item).unwrap_err();

        assert_eq!(
            error.to_string(),
            "type_ignore with empty array is not allowed. Use type_ignore without equals for catch-all, or specify rules in the array.",
        );
    }
}
