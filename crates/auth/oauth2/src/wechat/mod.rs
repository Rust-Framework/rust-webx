//! WeChat login protocols.
//!
//! WeChat exposes two different login protocols, and they are intentionally
//! kept next to each other under the same vendor namespace:
//!
//! | Protocol | Entry point | Flow |
//! |---|---|---|
//! | Web QR login | [`OAuth2Provider::wechat`](crate::OAuth2Provider::wechat) | Browser redirect, `state`, OAuth 2.0 token + userinfo |
//! | Mini Program login | [`mini::WechatMiniClient`] | `wx.login()` code → `jscode2session` → `openid` |
//!
//! The web preset remains in the provider table because it is one shape among
//! the OAuth 2.0 providers. The Mini Program flow is not OAuth 2.0 (no
//! redirect, no `state`, no PKCE) and therefore has its own protocol client.
//! Both ultimately leave account linking, tenant selection and session policy
//! to the application.

pub mod mini;

pub use mini::{MiniIdentity, WechatMiniClient, WechatMiniConfig, ERROR_INVALID_CODE};
