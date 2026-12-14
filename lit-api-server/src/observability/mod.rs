pub mod fairing;

pub use fairing::{CorrelationId, ObservabilityFairing, RequestSpan};

#[cfg(test)]
pub(crate) mod log_capture;
