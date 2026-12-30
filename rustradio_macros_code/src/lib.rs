use std::borrow::Cow;
use std::marker::{Send, Sync};

use proc_macro2::TokenStream;
use quote::quote;
use syn::{Attribute, Data, DeriveInput, Fields, Meta};

static FIELD_ATTRS: &[&str] = &["in", "out", "default", "into", "sample_rate"];

/// Check if named attribute is in the list of attributes.
///
/// Panic if there's an attribute not in the valid list provided.
// See example at:
// * https://docs.rs/syn/latest/syn/struct.Attribute.html#method.parse_nested_meta
// * https://docs.rs/syn/latest/syn/meta/fn.parser.html
#[must_use]
fn has_attr<'a, I: IntoIterator<Item = &'a Attribute>>(
    attrs: I,
    name: &str,
    valid: &[&str],
) -> bool {
    attrs.into_iter().any(|attr| {
        //eprintln!("{:?}", attr);
        let Meta::List(meta_list) = &attr.meta else {
            return false;
        };
        //eprintln!("  {:?}", attr.meta);
        if !meta_list.path.is_ident("rustradio") {
            return false;
        }
        let mut found = false;
        attr.parse_nested_meta(|meta| {
            let s = meta.path.get_ident().expect("path without ident");
            assert!(valid.iter().any(|v| s == v), "Invalid attr {s}");
            found |= meta.path.is_ident(name);
            if meta.path.is_ident("sample_rate") {
                let _: syn::LitStr = meta.value()?.parse()?;
            }
            Ok(())
        })
        .expect("parse_nested_meta()");
        found
    })
}

#[derive(Default, PartialEq, Debug)]
enum SyncBlock {
    // `sync`. Pass tags through as is.
    Value,
    // `sync_tag`. Also allow tag modification.
    Tag,
    // `sync_nocopy_tag`. Like `sync_tag` but for NoCopy.
    NoCopyTag,
    #[default]
    General,
}

#[derive(Default)]
#[allow(clippy::struct_excessive_bools)]
struct StructAttrs {
    internal: bool,
    custom_name: bool,
    generate_new: bool,
    noeof: bool,
    sync: SyncBlock,
    bounds: Option<syn::WhereClause>,
}

impl StructAttrs {
    #[must_use]
    fn path(&self) -> proc_macro2::TokenStream {
        if self.internal {
            quote! { crate }
        } else {
            quote! { rustradio }
        }
    }
    #[must_use]
    fn parse(attrs: &[Attribute]) -> StructAttrs {
        let mut ret = StructAttrs::default();
        let mut bounds = Vec::new();
        attrs
            .iter()
            .filter_map(|attr| match &attr.meta {
                Meta::List(l) => Some(l),
                _ => None,
            })
            .filter(|list| list.path.is_ident("rustradio"))
            .for_each(|list| {
                list.parse_nested_meta(|meta| {
                    let s = meta.path.get_ident().expect("failed to get ident");
                    match s.to_string().as_str() {
                        "bound" => {
                            let value = meta.value()?;
                            let lit: syn::LitStr = value.parse()?;
                            bounds.push(lit.value());
                        }
                        "crate" => ret.internal = true,
                        "custom_name" => ret.custom_name = true,
                        "noeof" => ret.noeof = true,
                        "new" => ret.generate_new = true,
                        "sync" => {
                            assert_eq!(
                                ret.sync,
                                SyncBlock::General,
                                "Only one sync tag can be used"
                            );
                            ret.sync = SyncBlock::Value;
                        }
                        "sync_tag" => {
                            assert_eq!(
                                ret.sync,
                                SyncBlock::General,
                                "Only one sync tag can be used"
                            );
                            ret.sync = SyncBlock::Tag;
                        }
                        "sync_nocopy_tag" => {
                            assert_eq!(
                                ret.sync,
                                SyncBlock::General,
                                "Only one sync tag can be used"
                            );
                            ret.sync = SyncBlock::NoCopyTag;
                        }
                        other => panic!("invalid attr {other}"),
                    }
                    Ok(())
                })
                .unwrap();
            });
        let w: syn::WhereClause = syn::parse_str(&format!("where {}", bounds.join(","))).unwrap();
        ret.bounds = Some(w);
        ret
    }
}

#[must_use]
fn merge_where_clauses(
    struct_clause: Option<&syn::WhereClause>,
    macro_clause: Option<&syn::WhereClause>,
) -> Option<syn::WhereClause> {
    match (struct_clause, macro_clause) {
        (None, None) => None,
        (Some(clause), None) | (None, Some(clause)) => Some(clause.clone()),
        (Some(struct_clause), Some(macro_clause)) => {
            let mut combined = struct_clause.clone();
            combined.predicates.extend(macro_clause.predicates.clone());
            Some(combined)
        }
    }
}

#[derive(PartialEq, Eq)]
enum StreamField {
    Scalar,
    Optional,
    Vector,
}

impl StreamField {
    fn of(field: &syn::Field) -> Self {
        if let syn::Type::Path(ty) = &field.ty
            && let Some(segment) = ty.path.segments.last()
        {
            if segment.ident == "Option" {
                return Self::Optional;
            }
            if segment.ident == "Vec" {
                return Self::Vector;
            }
        }
        Self::Scalar
    }
}

struct Parsed<'a> {
    name: &'a syn::Ident,
    attrs: StructAttrs,
    generics: (
        syn::ImplGenerics<'a>,
        syn::TypeGenerics<'a>,
        Option<syn::WhereClause>,
    ),
    struct_where: Option<&'a syn::WhereClause>,
    inputs: Vec<&'a syn::Field>,
    outputs: Vec<&'a syn::Field>,
    defaults: Vec<&'a syn::Field>,
    parms: Vec<(bool, &'a syn::Field)>,
}

impl<'a> Parsed<'a> {
    fn parse(input: &'a DeriveInput) -> Result<Self, Box<dyn std::error::Error>> {
        let Data::Struct(data_struct) = &input.data else {
            return Err(Box::<dyn std::error::Error + Send + Sync>::from(
                "can only use on struct",
            ));
        };
        let Fields::Named(fields_named) = &data_struct.fields else {
            return Err(Box::<dyn std::error::Error + Send + Sync>::from(format!(
                "Fields is unexpected: {:?}",
                data_struct.fields
            )));
        };
        let attrs = StructAttrs::parse(&input.attrs);
        let (generics, struct_where) = {
            let (a, b, w) = input.generics.split_for_impl();
            let w2 = merge_where_clauses(w, attrs.bounds.as_ref());
            ((a, b, w2), w)
        };
        Ok(Self {
            name: &input.ident,
            attrs,
            generics,
            struct_where,
            inputs: fields_named
                .named
                .iter()
                .filter(|field| has_attr(&field.attrs, "in", FIELD_ATTRS))
                .collect(),
            outputs: fields_named
                .named
                .iter()
                .filter(|field| has_attr(&field.attrs, "out", FIELD_ATTRS))
                .collect(),
            defaults: fields_named
                .named
                .iter()
                .filter(|field| has_attr(&field.attrs, "default", FIELD_ATTRS))
                .collect(),
            parms: fields_named
                .named
                .iter()
                .filter(|field| {
                    !has_attr(&field.attrs, "in", FIELD_ATTRS)
                        && !has_attr(&field.attrs, "out", FIELD_ATTRS)
                        && !has_attr(&field.attrs, "default", FIELD_ATTRS)
                })
                .map(|field| (has_attr(&field.attrs, "into", FIELD_ATTRS), field))
                .collect(),
        })
    }
    #[must_use]
    fn parm_name_types(&self) -> Vec<proc_macro2::TokenStream> {
        self.parms
            .iter()
            .map(|(is_into, field)| {
                let name = field.ident.as_ref().unwrap();
                let ty = if *is_into {
                    Cow::Owned(syn::parse_str(&format!("Into{name}")).unwrap())
                } else {
                    Cow::Borrowed(&field.ty)
                };
                quote! { #name: #ty }
            })
            .collect()
    }
    #[must_use]
    fn in_names(&self) -> Vec<&syn::Ident> {
        self.inputs
            .iter()
            .map(|field| field.ident.as_ref().unwrap())
            .collect()
    }
    #[must_use]
    fn out_names(&self) -> Vec<&syn::Ident> {
        self.outputs
            .iter()
            .map(|field| field.ident.as_ref().unwrap())
            .collect()
    }
    #[must_use]
    fn in_tag_names(&self) -> Vec<syn::Ident> {
        self.inputs
            .iter()
            .map(|field| {
                let name = field.ident.as_ref().unwrap();
                syn::parse_str(&format!("{name}_tag")).unwrap()
            })
            .collect()
    }
    #[must_use]
    fn out_tag_names(&self) -> Vec<syn::Ident> {
        self.outputs
            .iter()
            .map(|field| {
                let name = field.ident.as_ref().unwrap();
                syn::parse_str(&format!("{name}_tag")).unwrap()
            })
            .collect()
    }
    #[must_use]
    fn out_tag_names_tmp(&self) -> Vec<syn::Ident> {
        self.outputs
            .iter()
            .map(|field| {
                let name = field.ident.as_ref().unwrap();
                syn::parse_str(&format!("{name}_tag_tmp")).unwrap()
            })
            .collect()
    }
    #[must_use]
    fn out_names_samp(&self) -> Vec<syn::Ident> {
        self.outputs
            .iter()
            .map(|field| {
                let name = field.ident.as_ref().unwrap();
                syn::parse_str(&format!("{name}_sample")).unwrap()
            })
            .collect()
    }
    #[must_use]
    fn parm_into_names(&self) -> Vec<&syn::Ident> {
        self.parms
            .iter()
            .filter_map(|(is_into, field)| {
                if *is_into {
                    Some(field.ident.as_ref().unwrap())
                } else {
                    None
                }
            })
            .collect()
    }
    #[must_use]
    fn parm_no_into_names(&self) -> Vec<&syn::Ident> {
        self.parms
            .iter()
            .filter_map(|(is_into, field)| {
                if *is_into {
                    None
                } else {
                    Some(field.ident.as_ref().unwrap())
                }
            })
            .collect()
    }
    #[must_use]
    fn parm_into_types(&self) -> Vec<TokenStream> {
        self.parms
            .iter()
            .filter_map(|(is_into, field)| {
                if *is_into {
                    let ty = &field.ty;
                    let field_name = field.ident.as_ref().unwrap();
                    let gen_name: syn::Type = syn::parse_str(&format!("Into{field_name}")).unwrap();
                    Some(quote! { #gen_name: Into<#ty> })
                } else {
                    None
                }
            })
            .collect()
    }
    #[must_use]
    fn fields_defaulted(&self) -> Vec<TokenStream> {
        self.defaults
            .iter()
            .map(|field| {
                let field_name = field.ident.as_ref().unwrap();
                let ty = &field.ty;
                quote! { #field_name: <#ty>::default() }
            })
            .collect()
    }
    #[must_use]
    fn expand_sync_nocopy_work(&self) -> Option<TokenStream> {
        match self.attrs.sync {
            SyncBlock::NoCopyTag => {}
            SyncBlock::General | SyncBlock::Tag | SyncBlock::Value => return None,
        }
        let name = self.name;
        let path = self.attrs.path();
        let (impl_generics, ty_generics, where_clause) = &self.generics;
        let in_names = self.in_names();
        let in_tag_names = self.in_tag_names();
        let out_names = self.out_names();
        let out_tag_names = self.out_tag_names();
        Some(quote! {
            impl #impl_generics #path::block::Block for #name #ty_generics #where_clause {
                fn work(&mut self) -> #path::Result<#path::block::BlockRet> {
                    use #path::block::BlockRet;
                    loop {
                        #(if self.#out_names.remaining() == 0 {
                            return Ok(BlockRet::WaitForStream(&self.#out_names, 1));
                        })*
                        #(if self.#in_names.is_empty() {
                            return Ok(BlockRet::WaitForStream(&self.#in_names, 1));
                        })*
                        #(let (#in_names, #in_tag_names) = self.#in_names.pop().expect("can't happen: we checked");)*
                        let (#(#out_names, #out_tag_names),*) = self.process_sync_tags(#(#in_names, &#in_tag_names),*);
                        #(self.#out_names.push(#out_names, #out_tag_names);)*
                    }
                }
            }
        })
    }

    #[allow(clippy::too_many_lines)]
    #[must_use]
    fn expand_sync_work(&self) -> Option<TokenStream> {
        match self.attrs.sync {
            SyncBlock::General | SyncBlock::NoCopyTag => return None,
            SyncBlock::Tag | SyncBlock::Value => {}
        }
        let name = self.name;
        let path = self.attrs.path();
        let (impl_generics, ty_generics, where_clause) = &self.generics;
        let in_names = self.in_names();
        let out_names = self.out_names();
        let out_tag_names = self.out_tag_names();
        let out_tag_names_tmp = self.out_tag_names_tmp();
        let out_names_samp = self.out_names_samp();
        let in_tag_names = self.in_tag_names();
        let first = &in_names[0];
        let rest = &in_names[1..];
        // Equal-length slices keep iterator termination checks out of the
        // sample loop and let LLVM vectorize independent samples.
        let it = if in_names.len() == 1 {
            quote! { #first.slice()[..n].iter() }
        } else {
            quote! { #first.slice()[..n].iter()#(.zip(#rest.slice()[..n].iter()))* }
        };
        let write_samples = quote! {
            for ((#(#out_names_samp),*), #(#out_names,)*) in itertools::izip!(it, #(#out_names.slice()[..n].iter_mut()),*) {
                (#(*#out_names),*) = (#(#out_names_samp),*);
            }
        };
        let first_tags = &in_tag_names[0];
        let process = if matches!(self.attrs.sync, SyncBlock::Value) {
            let (last_output, other_outputs) = out_names.split_last().unwrap();
            quote! {
                let it = #it.map(|(#(#in_names),*)| self.process_sync(#(*#in_names),*));
                #write_samples
                // Only the first input's tags are forwarded, once per batch.
                let #first_tags = #first.consume(n);
                #(#rest.consume_discard_tags(n);)*
                #(#other_outputs.produce(n, &#first_tags);)*
                #last_output.produce(n, #first_tags);
            }
        } else {
            let span = proc_macro2::Span::mixed_site();
            let consumed = syn::Ident::new("consumed", span);
            let result = syn::Ident::new("result", span);
            let pos = syn::Ident::new("pos", span);
            let process_sample = quote! {
                let (#(#out_names, #out_tag_names_tmp),*) = self.process_sync_tags(#(*#in_names, #in_tag_names),*);
                #(
                    let #out_tag_names_tmp: Vec<#path::stream::Tag> = #out_tag_names_tmp;
                    for mut tag in #out_tag_names_tmp {
                        tag.set_pos(#pos);
                        #out_tag_names.push(tag);
                    }
                )*
                (#(#out_names),*)
            };
            quote! {
                #(let mut #out_tag_names = Vec::new();)*
                #(let mut #in_names = #in_names;)*
                let mut #consumed = 0;
                // A callback owns its tags even if it panics. Consume through the
                // sample handed to it, leaving later samples and tags together.
                let #result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if true #(&& #in_names.tags().next().is_none_or(|tag| tag.pos() >= n))* {
                        let it = #it.enumerate().map(|(#pos, (#(#in_names),*))| {
                            #(let #in_tag_names = Vec::new();)*
                            #consumed = #pos + 1;
                            #process_sample
                        });
                        #write_samples
                    } else {
                        let it = (0..n).map(|#pos| {
                            #consumed = #pos + 1;
                            #(let #in_tag_names = #in_names.take_tags_at(#pos);
                              let #in_names = &#in_names.slice()[#pos];)*
                            #process_sample
                        });
                        #write_samples
                    }
                }));
                #(#in_names.consume_discard_tags(#consumed);)*
                if let Err(panic) = #result {
                    std::panic::resume_unwind(panic);
                }
                #(#out_names.produce(n, #out_tag_names);)*
            }
        };
        Some(quote! {
            impl #impl_generics #path::block::Block for #name #ty_generics #where_clause {
                fn work(&mut self) -> #path::Result<#path::block::BlockRet> {
                    loop {
                        // First check if there's input. Acquiring a read buffer
                        // is more expensive than aquiring a write buf.
                        //
                        // We are expecting that most processing will be done on
                        // the receive path sourced by an SDR, so we are
                        // optimizing for its common case that the source stream
                        // is the blocking factor.
                        //
                        // More specifically, by choosing to check the input
                        // block first, we are optimizing for the throttling
                        // block being upstream.
                        //
                        // This will not be true for some paths:
                        // * Transmit path, where throttling is downstream
                        //   hardware. Yes, but it's expected that this path is
                        //   shorter and simpler.
                        // * File-to-file, or other paths where there is no
                        //   throttling block. Yes, but we here prefer
                        //   optimizing for the steady state of a hardware
                        //   attached graph.
                        //
                        // In any case, this is a tiny micro optimization, so
                        // this comment is probably overthinking it.
                        let mut n = usize::MAX;
                        #(let #in_names = self.#in_names.read_buf()?;
                          n = n.min(#in_names.len());
                          if n == 0 {
                              return Ok(#path::block::BlockRet::WaitForStream(&self.#in_names, 1));
                          })*

                        // Acquire all output buffers.
                        #(let mut #out_names = self.#out_names.write_buf()?;
                          n = n.min(#out_names.len());
                          if n == 0 {
                              return Ok(#path::block::BlockRet::WaitForStream(&self.#out_names, 1));
                          })*

                        // Run the process loop.
                        #process
                    }
                }
            }
        })
    }
    #[must_use]
    fn expand_new(&self) -> Option<TokenStream> {
        if !self.attrs.generate_new {
            return None;
        }
        let name = self.name;
        let (impl_generics, ty_generics, where_clause) = &self.generics;
        // Defaulted inputs still participate in processing and EOF generation,
        // but their constructor values come only from Default.
        let inputs: Vec<_> = self
            .inputs
            .iter()
            .filter(|field| !has_attr(&field.attrs, "default", FIELD_ATTRS))
            .collect();
        let in_names = inputs.iter().map(|field| field.ident.as_ref().unwrap());
        let in_name_types = inputs.iter().map(|field| {
            let name = &field.ident;
            let ty = &field.ty;
            quote! { #name: #ty }
        });

        // Extract non-default outputs. They'll be parameters to `new()`, while
        // the defaulted ones will just be defaulted. Their output status is not
        // needed here.
        let outputs: Vec<_> = self
            .outputs
            .iter()
            .filter(|field| !has_attr(&field.attrs, "default", FIELD_ATTRS))
            .collect();
        let out_names: Vec<_> = outputs
            .iter()
            .map(|field| field.ident.as_ref().unwrap())
            .collect();
        let out_types: Vec<_> = outputs.iter().map(|field| &field.ty).collect();

        let parm_into_types = self.parm_into_types();
        let parm_into_names = self.parm_into_names();
        let parm_no_into_names = self.parm_no_into_names();
        let parm_name_types = self.parm_name_types();
        let fields_defaulted = self.fields_defaulted();
        let path = self.attrs.path();
        // Only copying outputs allocate a system buffer. No-copy queues keep
        // their infallible constructors.
        let copying_outputs: Vec<_> = out_types.iter().map(|ty| {
            matches!(ty, syn::Type::Path(p) if p.path.segments.last().is_some_and(|s| s.ident == "WriteStream"))
        }).collect();
        let fallible = copying_outputs.iter().any(|copying| *copying);
        let output_tuple =
            quote! { (Self #(,<#out_types as #path::stream::StreamReadSide>::ReadSide)*) };
        let return_type = if fallible {
            quote! { #path::Result<#output_tuple> }
        } else {
            output_tuple
        };
        let create_outputs = out_names
            .iter()
            .zip(out_types.iter())
            .zip(copying_outputs)
            .map(|((name, ty), copying)| {
                if copying {
                    quote! { let #name = <#ty>::new()?; }
                } else {
                    quote! { let #name = <#ty>::new(); }
                }
            });
        let value = quote! {
            ({ let block = Self {
                #(#in_names,)*
                #(#out_names: #out_names.0,)*
                #(#parm_into_names: #parm_into_names.into(),)*
                #(#parm_no_into_names,)*
                #(#fields_defaulted,)*
            }; block.init_output_metadata(); block }#(,#out_names.1)*)
        };
        let value = if fallible {
            quote! { Ok(#value) }
        } else {
            value
        };
        let constructor_doc = if fallible {
            "Create the block and its outputs, propagating stream allocation errors."
        } else {
            "Create the block and its outputs."
        };
        let must_use = (!fallible).then(|| quote! { #[must_use] });
        Some(quote! {
            impl #impl_generics #name #ty_generics #where_clause {
                #[doc = #constructor_doc]
                #must_use
                pub fn new #(<#parm_into_types>),*(#(#in_name_types,)*#(#parm_name_types),*) -> #return_type {
                    #(#create_outputs)*
                    #value
                }
            }
        })
    }

    #[must_use]
    fn expand_block_metadata(&self) -> TokenStream {
        let name = self.name;
        let name_str = name.to_string();
        let path = self.attrs.path();
        let stream_ids = |method: &str, fields: &[&syn::Field]| {
            let method = syn::Ident::new(method, name.span());
            if fields.is_empty() {
                return quote! {
                    fn #method(&self) -> ::std::vec::Vec<usize> {
                        ::std::vec::Vec::new()
                    }
                };
            }
            let ids = fields.iter().map(|field| {
                let id = field.ident.as_ref().unwrap();
                match StreamField::of(field) {
                    StreamField::Scalar => quote! { ::std::iter::once(self.#id.id()) },
                    StreamField::Optional | StreamField::Vector => {
                        quote! { self.#id.iter().map(|stream| stream.id()) }
                    }
                }
            });
            quote! {
                fn #method(&self) -> ::std::vec::Vec<usize> {
                    ::std::iter::empty()#(.chain(#ids))*.collect()
                }
            }
        };
        let inputs = stream_ids("input_stream_ids", &self.inputs);
        let outputs = stream_ids("output_stream_ids", &self.outputs);
        let nameval = if self.attrs.custom_name {
            quote! { self.custom_name() }
        } else {
            quote! { #name_str }
        };
        let (impl_generics, ty_generics, _) = &self.generics;
        let struct_where = &self.struct_where;
        quote! {
            impl #impl_generics #path::block::BlockMetadata for #name #ty_generics #struct_where {
                fn block_name(&self) -> &str {
                    #nameval
                }
                #inputs
                #outputs
            }
        }
    }
    #[must_use]
    fn expand_eof(&self) -> Option<TokenStream> {
        if self.attrs.noeof {
            return None;
        }
        let name = self.name;
        let path = self.attrs.path();
        let (impl_generics, ty_generics, _) = &self.generics;
        let where_clause = &self.struct_where;
        if self.inputs.is_empty() {
            // TODO: should we really generate this eof() just because there are no
            // inputs?
            return Some(quote! {
                 impl #impl_generics #path::block::BlockEOF for #name #ty_generics #where_clause {
                    fn eof(&mut self) -> bool {
                        false
                    }
                 }
            });
        }
        let checks = self.inputs.iter().map(|field| {
            let id = field.ident.as_ref().unwrap();
            if StreamField::of(field) == StreamField::Vector {
                quote! { self.#id.iter().all(|stream| stream.eof()) }
            } else {
                quote! { self.#id.eof() }
            }
        });
        Some(quote! {
             impl #impl_generics #path::block::BlockEOF for #name #ty_generics #where_clause {
                fn eof(&mut self) -> bool {
                    #(#checks)&&*
                }
             }
        })
    }
    fn expand_output_metadata(&self) -> TokenStream {
        let name = self.name;
        let path = self.attrs.path();
        let (ig, tg, wc) = &self.generics;
        if self.outputs.is_empty() {
            return if self.attrs.generate_new {
                quote! { impl #ig #name #tg #wc { fn init_output_metadata(&self) {} } }
            } else {
                quote! {}
            };
        }
        let inputs = self.in_names();
        let default_rate = if matches!(
            self.attrs.sync,
            SyncBlock::Value | SyncBlock::Tag | SyncBlock::NoCopyTag
        ) {
            quote! { #path::stream::common_sample_rate([#(self.#inputs.sample_rate()),*]) }
        } else {
            quote! { None }
        };
        let outputs = self.outputs.iter().map(|field| {
            let method = quote::format_ident!("init_{}_metadata", field.ident.as_ref().unwrap());
            let id = field.ident.as_ref().unwrap();
            let label = id.to_string();
            let mut rate = default_rate.clone();
            for attr in &field.attrs {
                if attr.path().is_ident("rustradio") {
                    attr.parse_nested_meta(|meta| {
                        if meta.path.is_ident("sample_rate") {
                            let value: syn::LitStr = meta.value()?.parse()?;
                            let expr: syn::Expr = value.parse()?;
                            rate = quote! { #expr };
                        }
                        Ok(())
                    }).expect("output metadata attribute");
                }
            }
            let body = match StreamField::of(field) {
                StreamField::Scalar => quote! {
                    self.#id.initialize_block_output(block_name, #label, #rate);
                },
                StreamField::Optional => quote! {
                    if let Some(output) = &self.#id {
                        output.initialize_block_output(block_name, #label, #rate);
                    }
                },
                StreamField::Vector => quote! {
                    if !self.#id.is_empty() {
                        let rate = #rate;
                        for (index, output) in self.#id.iter().enumerate() {
                            let name = ::std::format!("{}[{}]", #label, index);
                            output.initialize_block_output(block_name, &name, rate);
                        }
                    }
                },
            };
            quote! { #[allow(dead_code)] fn #method(&self) { let block_name = #path::block::BlockMetadata::block_name(self); #body } }
        });
        let methods = self
            .outputs
            .iter()
            .map(|f| quote::format_ident!("init_{}_metadata", f.ident.as_ref().unwrap()));
        quote! { impl #ig #name #tg #wc {
            #[allow(dead_code)]
            fn init_output_metadata(&self) {
                #(self.#methods();)*
            }
            #(#outputs)*
            #[allow(dead_code)]
            fn with_output_metadata(self) -> Self { self.init_output_metadata(); self }
        } }
    }
    #[must_use]
    fn expand(&self) -> TokenStream {
        let e: Vec<_> = [
            self.expand_new(),
            self.expand_sync_nocopy_work(),
            self.expand_sync_work(),
            Some(self.expand_block_metadata()),
            Some(self.expand_output_metadata()),
            self.expand_eof(),
        ]
        .into_iter()
        .flatten()
        .collect();
        quote! {
            #(#e)*
        }
    }
}

/// Backend function for the `rustradio_macros::Block` derive macro.
///
/// Use the macro, not this function.
///
/// # Panics
///
/// Checks that there's at least one input and output for sync.
#[must_use]
pub fn derive_block(input: TokenStream) -> TokenStream {
    let input = syn::parse2::<syn::DeriveInput>(input).unwrap();
    let p = Parsed::parse(&input).unwrap();
    if p.attrs.sync != SyncBlock::General
        && let Some(field) = p
            .inputs
            .iter()
            .chain(&p.outputs)
            .find(|field| StreamField::of(field) == StreamField::Vector)
    {
        return syn::Error::new_spanned(
            &field.ty,
            "vector stream fields require a handwritten work() implementation without sync, sync_tag, or sync_nocopy_tag",
        )
        .into_compile_error();
    }
    if p.attrs.generate_new
        && let Some(field) = p.outputs.iter().find(|field| {
            StreamField::of(field) == StreamField::Vector
                && !has_attr(&field.attrs, "default", FIELD_ATTRS)
        })
    {
        return syn::Error::new_spanned(
            &field.ty,
            "vector outputs require #[rustradio(out, default)] or a handwritten constructor",
        )
        .into_compile_error();
    }
    // Sanity check.
    match p.attrs.sync {
        SyncBlock::Value | SyncBlock::Tag | SyncBlock::NoCopyTag => {
            assert_ne!(p.inputs, [] as [&syn::Field; 0]);
            assert_ne!(p.outputs, [] as [&syn::Field; 0]);
        }
        SyncBlock::General => {}
    }
    p.expand()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derive_baseline() {
        let input = quote! { struct MyBlock {} };
        let actual = derive_block(input);

        assert!(actual.to_string().contains("BlockEOF for MyBlock"));
        assert!(actual.to_string().contains("BlockMetadata for MyBlock"));
        assert!(!actual.to_string().contains("process_sync"));
        assert!(!actual.to_string().contains("custom_name"));
        assert!(
            !actual.to_string().contains("fn work "),
            "{}",
            actual.to_string()
        );
        assert!(
            !actual.to_string().contains("fn new "),
            "{}",
            actual.to_string()
        );
        assert!(
            !actual.to_string().contains("fn out "),
            "{}",
            actual.to_string()
        );
        assert!(actual.to_string().contains("fn eof "));
    }

    #[test]
    fn derive_minimal() {
        let input = quote! { struct MyBlock {} };
        let actual = derive_block(input);
        let expected = quote! {
            impl rustradio::block::BlockMetadata for MyBlock {
                fn block_name(&self) -> &str {
                    "MyBlock"
                }
                fn input_stream_ids(&self) -> ::std::vec::Vec<usize> {
                    ::std::vec::Vec::new()
                }
                fn output_stream_ids(&self) -> ::std::vec::Vec<usize> {
                    ::std::vec::Vec::new()
                }
            }
            impl rustradio::block::BlockEOF for MyBlock {
                fn eof (& mut self) -> bool { false }
            }
        };
        assert_eq!(actual.to_string(), expected.to_string());
    }

    #[test]
    fn derive_some_options() {
        let input = quote! {
            #[rustradio(crate, new, custom_name)]
            struct MyBlock {
                #[rustradio(in)]
                src: ReadStream<Float>,
                #[rustradio(out)]
                dst: WriteStream<Complex>,
                #[rustradio(default)]
                foo: u32,
                bar: Float,
                #[rustradio(into)]
                baz: usize,
            }
        };
        let actual = derive_block(input);
        let expected = quote! {
            impl MyBlock {
                #[doc = "Create the block and its outputs, propagating stream allocation errors."]
                pub fn new<Intobaz: Into<usize> >(
                    src: ReadStream <Float>,
                    bar: Float,
                    baz: Intobaz) -> crate::Result<(Self, <WriteStream<Complex> as crate::stream::StreamReadSide>::ReadSide)> {
                    let dst = <WriteStream<Complex> >::new()?;
                    Ok(({ let block = Self {
                        src,
                        dst: dst.0,
                        baz: baz.into(),
                        bar,
                        foo: <u32>::default(),
                    }; block.init_output_metadata(); block }, dst.1))
                }
            }
            impl crate::block::BlockMetadata for MyBlock {
                fn block_name(&self) -> &str {
                    self.custom_name()
                }
                fn input_stream_ids(&self) -> ::std::vec::Vec<usize> {
                    ::std::iter::empty().chain(::std::iter::once(self.src.id())).collect()
                }
                fn output_stream_ids(&self) -> ::std::vec::Vec<usize> {
                    ::std::iter::empty().chain(::std::iter::once(self.dst.id())).collect()
                }
            }
            impl MyBlock {
                #[allow(dead_code)]
                fn init_output_metadata(&self) { self.init_dst_metadata(); }
                #[allow(dead_code)]
                fn init_dst_metadata(&self) {
                    let block_name = crate::block::BlockMetadata::block_name(self);
                    self.dst.initialize_block_output(block_name, "dst", None);
                }
                #[allow(dead_code)]
                fn with_output_metadata(self) -> Self { self.init_output_metadata(); self }
            }
            impl crate::block::BlockEOF for MyBlock {
                fn eof (& mut self) -> bool { self.src.eof() }
            }
        };
        assert_eq!(actual.to_string(), expected.to_string());
    }

    #[test]
    fn defaulted_inputs_are_not_constructor_arguments() {
        for output in [quote! { WriteStream<u8> }, quote! { NCWriteStream<u8> }] {
            let expansion = derive_block(quote! {
                #[rustradio(new)]
                struct MyBlock {
                    #[rustradio(in)]
                    src: ReadStream<u8>,
                    #[rustradio(in, default)]
                    auxiliary: DefaultInput,
                    #[rustradio(out)]
                    dst: #output,
                    parameter: usize,
                    #[rustradio(default)]
                    state: bool,
                }
            });
            let expansion = expansion.to_string();
            let signature = quote! { pub fn new(src: ReadStream<u8>, parameter: usize) };
            assert!(expansion.contains(&signature.to_string()), "{expansion}");
            assert_eq!(
                expansion
                    .matches("auxiliary : < DefaultInput > :: default ()")
                    .count(),
                1
            );
            // The default annotation must not remove an input from EOF logic.
            assert!(expansion.contains("self . auxiliary . eof ()"));
        }
    }

    #[test]
    fn rejects_vector_ports_in_generated_work() {
        for mode in ["sync", "sync_tag", "sync_nocopy_tag"] {
            let mode = syn::Ident::new(mode, proc_macro2::Span::call_site());
            let expansion = derive_block(quote! {
                #[rustradio(#mode)]
                struct MyBlock {
                    #[rustradio(in)]
                    src: Vec<ReadStream<u8>>,
                    #[rustradio(out)]
                    dst: WriteStream<u8>,
                }
            });
            assert!(
                expansion
                    .to_string()
                    .contains("vector stream fields require a handwritten work()")
            );
        }
    }

    #[test]
    fn rejects_vector_outputs_without_constructor_default() {
        let expansion = derive_block(quote! {
            #[rustradio(new)]
            struct MyBlock {
                #[rustradio(out)]
                dst: Vec<NCWriteStream<u8>>,
            }
        });
        assert!(
            expansion
                .to_string()
                .contains("vector outputs require #[rustradio(out, default)]")
        );
    }

    #[test]
    fn derive_custom_name() {
        let input = quote! { #[rustradio(custom_name)] struct MyBlock {} };
        let actual = derive_block(input);
        assert!(actual.to_string().contains("custom_name"));
    }

    #[test]
    fn derive_noeof() {
        let input = quote! { #[rustradio(noeof)] struct MyBlock {} };
        let actual = derive_block(input);
        assert!(
            !actual.to_string().contains("fn eof "),
            "{}",
            actual.to_string()
        );
    }

    #[test]
    #[should_panic]
    fn derive_sync_no_input() {
        let _ = derive_block(quote! {
            #[rustradio(sync)]
            struct MyBlock {
                #[rustradio(out)]
                dst: WriteStream<Float>,
            }
        });
    }

    #[test]
    #[should_panic]
    fn derive_sync_tag_no_output() {
        let _ = derive_block(quote! {
            #[rustradio(sync)]
            struct MyBlock {
                #[rustradio(in)]
                src: ReadStream<Float>,
            }
        });
    }

    #[test]
    #[should_panic]
    fn derive_sync_tag_no_input() {
        let _ = derive_block(quote! {
            #[rustradio(sync)]
            struct MyBlock {
                #[rustradio(out)]
                dst: WriteStream<Float>,
            }
        });
    }

    #[test]
    #[should_panic]
    fn derive_sync_no_output() {
        let _ = derive_block(quote! {
            #[rustradio(sync)]
            struct MyBlock {
                #[rustradio(in)]
                src: ReadStream<Float>,
            }
        });
    }

    #[test]
    fn derive_sync() {
        let input = quote! {
            #[rustradio(sync)]
            struct MyBlock {
                #[rustradio(in)]
                src: ReadStream<Float>,
                #[rustradio(out)]
                dst: WriteStream<Float>,
            }
        };
        let actual = derive_block(input);
        assert!(
            actual.to_string().contains("fn work "),
            "{}",
            actual.to_string()
        );
        assert!(!actual.to_string().contains("fn process_sync "));
        assert!(actual.to_string().contains("self . process_sync "));
        assert!(!actual.to_string().contains("process_sync_tags"));
    }

    #[test]
    fn derive_sync_tag() {
        let input = quote! {
            #[rustradio(sync_tag)]
            struct MyBlock {
                #[rustradio(in)]
                src: ReadStream<Float>,
                #[rustradio(out)]
                dst: WriteStream<Float>,
            }
        };
        let actual = derive_block(input);
        assert!(
            actual.to_string().contains("fn work "),
            "{}",
            actual.to_string()
        );
        assert!(
            !actual.to_string().contains("fn process_sync"),
            "{}",
            actual.to_string()
        );
    }

    #[test]
    fn derive_struct_bad_combo() {
        for (name, q) in [
            (
                "sync and sync_tag",
                quote! {#[rustradio(sync,sync_tag)] struct B { } },
            ),
            (
                "sync and sync_nocopy_tag",
                quote! {#[rustradio(sync,sync_nocopy_tag)] struct B { } },
            ),
            (
                "sync_tag and sync_nocopy_tag",
                quote! {#[rustradio(sync_tag,sync_nocopy_tag)] struct B { } },
            ),
            ("empty bound", quote! {#[rustradio(bound)] struct B { } }),
            ("unknown attr", quote! {#[rustradio(in)] struct B { } }),
        ]
        .into_iter()
        {
            let result = std::panic::catch_unwind(|| {
                let _ = derive_block(q);
            });
            assert!(result.is_err(), "Expected {name} to panic. It didn't");
        }
    }

    #[test]
    fn derive_field_bad_combo() {
        for (name, q) in [
            // In and.
            ("in and out", quote! {struct B { #[rustradio(in, out)] } }),
            ("in and into", quote! {struct B { #[rustradio(in, into)] } }),
            // Out and.
            (
                "out and into",
                quote! {struct B { #[rustradio(out, into)] } },
            ),
            // Default and.
            (
                "into and default",
                quote! {struct B { #[rustradio(default, into)] } },
            ),
            // Unknown.
            ("unknown arg", quote! {struct B { #[rustradio(new)] } }),
        ]
        .into_iter()
        {
            let result = std::panic::catch_unwind(|| {
                let _ = derive_block(q);
            });
            assert!(result.is_err(), "Expected {name} to panic. It didn't");
        }
    }
}
