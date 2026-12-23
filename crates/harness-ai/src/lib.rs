//! The provider contract: message shapes, streaming events, stop reasons and capability
//! descriptors (FR-2). Everything above this crate sees the same shapes whichever model answers.

mod anthropic;
mod assembler;
mod descriptor;
mod discovery;
mod endpoint;
mod history;
mod http;
mod message;
mod openai;
pub mod partial_json;
mod provider;
mod sse;

pub use assembler::{Assembler, Interrupted};
pub use descriptor::{Capability, Catalogue, CatalogueError, ModelDescriptor, ModelId};
pub use discovery::{LOCAL_SERVERS, discover};
pub use endpoint::{ApiKey, Endpoint, HttpProvider, WireFormat};
/// How sensitive data is, for the crates above.
pub use harness_types::DataClass;
pub use history::compile;
pub use http::{Body, HttpRequest, HttpResponse, HttpTransport, Transport, TransportError};
pub use message::{Content, Message, Opaque, Request, Role, ToolSpec};
pub use provider::{BoxFuture, Completion, Event, Provider, ProviderError, StopReason, Usage};
pub use sse::SseReader;
