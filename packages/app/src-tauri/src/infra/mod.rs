//! `infra` — L0/L1 基础设施层（跨层共享的协议类型 + 数据库 + 加密 + 错误）

pub mod auth_path;
pub mod cancel;
pub mod decode;
pub mod file_validation;
pub mod image_store;
pub mod image_validation;
pub mod path_norm;
pub mod process;
pub mod protocol;
pub mod strings;
