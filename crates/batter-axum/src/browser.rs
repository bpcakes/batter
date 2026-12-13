//! Browser-carried opaque credential transport: origin validation, fixed-scope cookies,
//! mutation checks, response headers, and `BrowserCredentials` extraction.
//! Does not authenticate, authorize, configure CORS, or manage server-side sessions.
//!
//! ```compile_fail,E0432
//! use batter_axum::browser::read_cookie;
//! ```

mod cookie_transport;
mod credentials;
mod mutation;
mod origin;
mod private_response;

pub use cookie_transport::{
    BrowserCookie, CookieHeaderError, CookieHeaderPolicy, CookieLifetime, CookieMaxAge, CookieName,
    CookieNameError, CookiePolicyError, CookieValue, CookieValueError, CookieVisibility, SameSite,
    SetCookieError,
};
pub use credentials::{BrowserCredentials, BrowserCredentialsRejection};
pub(crate) use credentials::{CredentialAccess, record as record_credential_access};
pub use mutation::{
    FetchSitePolicy, MutationPolicy, MutationPolicyError, MutationRejection, RequiredHeader,
    RequiredHeaderError,
};
pub use origin::{BrowserOrigin, BrowserOriginError};
pub use private_response::{
    PrivateResponseFuture, PrivateResponsePolicy, PrivateResponseService,
    apply_private_response_headers, private_response,
};
