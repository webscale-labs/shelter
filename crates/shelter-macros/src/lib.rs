//! Attribute macros of the server.

use proc_macro::TokenStream;

/// An enum that the database stores, and that `FromStr` and `Into<&str>` read and write, as its
/// snake_case variant name. `#[treat::schema]` stays beside it: Treat looks for it in the source.
#[proc_macro_attribute]
pub fn stored_enum(_: TokenStream, item: TokenStream) -> TokenStream {
    let attributes = r#"
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        #[derive(::sea_orm::EnumIter, ::sea_orm::DeriveActiveEnum)]
        #[derive(::strum::EnumString, ::strum::IntoStaticStr)]
        #[sea_orm(
            rs_type = "String",
            db_type = "String(::sea_orm::prelude::StringLen::None)",
            rename_all = "snake_case"
        )]
        #[strum(serialize_all = "snake_case")]
    "#;
    let mut stored: TokenStream = attributes.parse().expect("the attributes are Rust");
    stored.extend(item);
    stored
}
