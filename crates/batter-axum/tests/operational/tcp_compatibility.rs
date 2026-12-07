use axum::Router;
use batter_axum::{
    AssembledHttp,
    low_level::{register_http_in, register_http_with_connect_info_in},
};
use batter_core::{RegistrationError, lifecycle::Supervisor};
use tokio::net::TcpListener;

#[test]
fn tcp_registration_preserves_explicit_target_type_arguments() {
    type Register =
        fn(&mut Supervisor, &'static str, TcpListener, Router) -> Result<(), RegistrationError>;
    type RegisterAssembled = fn(
        AssembledHttp,
        &mut Supervisor,
        &'static str,
        TcpListener,
    ) -> Result<(), RegistrationError>;

    let _: Register = register_http_in::<Supervisor>;
    let _: Register = register_http_with_connect_info_in::<Supervisor>;
    let _: RegisterAssembled = AssembledHttp::register_in::<Supervisor>;
    let _: RegisterAssembled = AssembledHttp::register_with_connect_info_in::<Supervisor>;
}
