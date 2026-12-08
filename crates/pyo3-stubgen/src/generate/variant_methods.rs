use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;

use crate::{
    TypeInfo,
    generate::{MethodDef, MethodType, Parameter, ParameterDefault, Parameters},
    type_info::{ParameterKind, PyComplexEnumInfo, VariantForm, VariantInfo},
};

pub(super) fn get_variant_methods(
    enum_info: &PyComplexEnumInfo,
    info: &VariantInfo,
) -> IndexMap<String, Vec<MethodDef>> {
    let full_class_name = format!("{}.{}", enum_info.pyclass_name, info.pyclass_name);

    let mut methods: IndexMap<String, Vec<MethodDef>> = IndexMap::new();

    methods
        .entry("__new__".to_string())
        .or_default()
        .push(MethodDef {
            name: "__new__",
            parameters: Parameters::from_infos(info.constr_args),
            r#return: TypeInfo {
                name: full_class_name,
                source_module: None,
                import: HashSet::new(),
                type_refs: HashMap::new(),
            },
            doc: "",
            r#type: MethodType::New,
            is_async: false,
            deprecated: None,
            type_ignored: None,
            is_overload: false,
        });

    if let VariantForm::Tuple = info.form {
        let len_name = "__len__";
        methods
            .entry(len_name.to_string())
            .or_default()
            .push(MethodDef {
                name: len_name,
                parameters: Parameters::new(),
                r#return: TypeInfo::builtin("int"),
                doc: "",
                r#type: MethodType::Instance,
                is_async: false,
                deprecated: None,
                type_ignored: None,
                is_overload: false,
            });

        let getitem_name = "__getitem__";
        methods
            .entry(getitem_name.to_string())
            .or_default()
            .push(MethodDef {
                name: getitem_name,
                parameters: Parameters {
                    positional_only: vec![Parameter {
                        name: "key",
                        kind: ParameterKind::PositionalOnly,
                        type_info: TypeInfo::builtin("int"),
                        default: ParameterDefault::None,
                    }],
                    ..Parameters::new()
                },
                r#return: TypeInfo::any(),
                doc: "",
                r#type: MethodType::Instance,
                is_async: false,
                deprecated: None,
                type_ignored: None,
                is_overload: false,
            });
    }

    methods
}
