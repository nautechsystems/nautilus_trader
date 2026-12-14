use proc_macro2::TokenStream as TokenStream2;
use quote::{ToTokens, TokenStreamExt, quote};
use syn::{
    Error, FnArg, ItemFn, Result,
    parse::{Parse, ParseStream},
};

use super::{
    Attr, DeprecatedInfo, attr::IgnoreTarget, extract_deprecated, extract_documents,
    extract_return_type, parameter::Parameters, parse_args, parse_gen_stub_type_ignore,
    parse_pyo3_attrs, quote_option,
};
use crate::gen_stub::util::TypeOrOverride;

pub struct PyFunctionInfo {
    pub(crate) name: String,
    pub(crate) parameters: Parameters,
    pub(crate) r#return: Option<TypeOrOverride>,
    pub(crate) doc: TokenStream2,
    pub(crate) module: Option<String>,
    pub(crate) is_async: bool,
    pub(crate) deprecated: Option<DeprecatedInfo>,
    pub(crate) type_ignored: Option<IgnoreTarget>,
}

#[derive(Default)]
pub(crate) struct PyFunctionAttr {
    pub(crate) module: Option<String>,
}

impl Parse for PyFunctionAttr {
    fn parse(input: ParseStream) -> Result<Self> {
        let mut module = None;

        // Parse comma-separated key-value pairs
        while !input.is_empty() {
            let key: syn::Ident = input.parse()?;
            match key.to_string().as_str() {
                "module" => {
                    let _: syn::token::Eq = input.parse()?;
                    let value: syn::LitStr = input.parse()?;
                    module = Some(value.value());
                }
                _ => {
                    return Err(Error::new(
                        key.span(),
                        format!("Unknown parameter: {}", key),
                    ));
                }
            }

            // Check for comma separator
            if input.peek(syn::token::Comma) {
                let _: syn::token::Comma = input.parse()?;
            } else {
                break;
            }
        }

        Ok(Self { module })
    }
}

impl PyFunctionInfo {
    pub(super) fn from_item(item: &ItemFn, attr: PyFunctionAttr) -> Result<Self> {
        let doc = extract_documents(&item.attrs);
        let deprecated = extract_deprecated(&item.attrs);
        let type_ignored = parse_gen_stub_type_ignore(&item.attrs)?;
        let args = parse_args(item.sig.inputs.clone())?;
        let r#return = extract_return_type(&item.sig.output, &item.attrs)?;
        let mut name = None;
        let mut sig = None;
        let mut pyo3_module = None;
        let mut gen_stub_module = None;

        for attr in parse_pyo3_attrs(&item.attrs)? {
            match attr {
                Attr::Name(function_name) => name = Some(function_name),
                Attr::Signature(signature) => sig = Some(signature),
                Attr::Module(module_name) => pyo3_module = Some(module_name),
                Attr::GenStubModule(module_name) => gen_stub_module = Some(module_name),
                _ => {}
            }
        }

        // Validate: inline and standalone gen_stub modules must not conflict
        if let (Some(inline_mod), Some(standalone_mod)) = (&attr.module, &gen_stub_module)
            && inline_mod != standalone_mod
        {
            return Err(Error::new(
                item.sig.ident.span(),
                format!(
                    "Conflicting module specifications: #[gen_stub_pyfunction(module = \"{}\")] \
                         and #[gen_stub(module = \"{}\")]. Please use only one.",
                    inline_mod, standalone_mod
                ),
            ));
        }

        let name = name.unwrap_or_else(|| item.sig.ident.to_string());

        // Build parameters from args and signature
        let parameters = if let Some(sig) = sig {
            Parameters::new_with_sig(&args, &sig)?
        } else {
            Parameters::new(&args)
        };

        Ok(Self {
            name,
            parameters,
            r#return,
            doc,
            module: attr.module.or(gen_stub_module).or(pyo3_module),
            is_async: item.sig.asyncness.is_some(),
            deprecated,
            type_ignored,
        })
    }
}

impl ToTokens for PyFunctionInfo {
    fn to_tokens(&self, tokens: &mut TokenStream2) {
        let Self {
            r#return: ret,
            name,
            doc,
            parameters,
            module,
            is_async,
            deprecated,
            type_ignored,
        } = self;

        let ret_tt = if let Some(ret) = ret {
            match ret {
                TypeOrOverride::RustType { r#type } => {
                    let ty = r#type.clone();
                    quote! { <#ty as pyo3_stub_gen::PyStubType>::type_output }
                }
                TypeOrOverride::OverrideType {
                    type_repr, imports, ..
                } => {
                    let imports = imports.iter().collect::<Vec<&String>>();

                    quote! {
                        || ::pyo3_stub_gen::TypeInfo { name: #type_repr.to_string(), source_module: None, import: ::std::collections::HashSet::from([#(#imports.into(),)*]), type_refs: ::std::collections::HashMap::new() }
                    }
                }
            }
        } else {
            quote! { ::pyo3_stub_gen::type_info::no_return_type_output }
        };

        // let sig_tt = quote_option(sig);
        let module_tt = quote_option(module);
        let deprecated_tt = deprecated
            .as_ref()
            .map(|d| quote! { Some(#d) })
            .unwrap_or_else(|| quote! { None });

        let type_ignored_tt = if let Some(target) = type_ignored {
            match target {
                IgnoreTarget::All => {
                    quote! { Some(::pyo3_stub_gen::type_info::IgnoreTarget::All) }
                }
                IgnoreTarget::SpecifiedLits(rules) => {
                    let rule_strs: Vec<String> = rules.iter().map(|lit| lit.value()).collect();
                    quote! {
                        Some(::pyo3_stub_gen::type_info::IgnoreTarget::Specified(
                            &[#(#rule_strs),*] as &[&str]
                        ))
                    }
                }
            }
        } else {
            quote! { None }
        };

        tokens.append_all(quote! {
            ::pyo3_stub_gen::type_info::PyFunctionInfo {
                name: #name,
                parameters: #parameters,
                r#return: #ret_tt,
                doc: #doc,
                module: #module_tt,
                is_async: #is_async,
                deprecated: #deprecated_tt,
                type_ignored: #type_ignored_tt,
            }
        })
    }
}

// `#[gen_stub(xxx)]` is not a valid proc_macro_attribute
// it's only designed to receive user's setting.
// We need to remove all `#[gen_stub(xxx)]` before print the item_fn back
pub fn prune_attrs(item_fn: &mut ItemFn) {
    super::attr::prune_attrs(&mut item_fn.attrs);
    for arg in item_fn.sig.inputs.iter_mut() {
        if let FnArg::Typed(pat_type) = arg {
            super::attr::prune_attrs(&mut pat_type.attrs);
        }
    }
}
