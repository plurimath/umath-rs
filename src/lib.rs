//! Parse shared PARG artifacts to raw stage trees. No typed model or writer API.
mod languages;
#[cfg(feature = "wasm")]
pub mod wasm;
#[cfg(feature="models")]
#[rustfmt::skip]
pub mod generated;
#[cfg(feature = "ffi")]
pub mod ffi;
#[cfg(feature = "python")]
pub mod python;
mod replay;
#[cfg(feature = "ruby")]
pub mod ruby;
#[cfg(any(feature = "python", feature = "ruby"))]
pub(crate) mod transport;
#[cfg(feature = "models")]
pub mod typed;
use parsanol::parg::bindings_artifact::PargBindingsArtifact;
use parsanol::{PargArtifact, PargError};
use serde_json::Value;
use std::{collections::HashMap, fmt};

pub const LANGUAGE: &str = "unicode";
pub const ENGINE: &str = "parsanol-rust-native/0.20.7";

#[derive(Debug)]
pub enum Error {
    Runtime(PargError),
    UnsupportedDecimal(String),
    NoFormula,
    MissingCapture(&'static str),
    InvalidWrappers(serde_json::Error),
    Resource(&'static str),
}
impl From<PargError> for Error {
    fn from(e: PargError) -> Self {
        Self::Runtime(e)
    }
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Runtime(e) => write!(f, "{e}"),
            Self::UnsupportedDecimal(s) => write!(f, "unsupported decimal marker {s:?}"),
            Self::NoFormula => write!(f, "input has no formula"),
            Self::MissingCapture(s) => write!(f, "artifact lacks capture {s}"),
            Self::InvalidWrappers(e) => write!(f, "invalid wrapper table: {e}"),
            Self::Resource(what) => write!(f, "engine resource unavailable: {what}"),
        }
    }
}
impl std::error::Error for Error {}
impl Error {
    /// UTF-8 byte offset in the preprocessed grammar input; never caller-coordinate remapping.
    pub fn byte_offset(&self) -> Option<usize> {
        match self {
            Self::Runtime(PargError::ParseWire { offset, .. }) => Some(*offset),
            _ => None,
        }
    }
}

/// Raw tree slices refer to `parsed_input`, which may differ from the caller input.
#[derive(Debug, Clone)]
pub struct Parsed {
    pub input: String,
    pub parsed_input: String,
    pub decimal: String,
    pub tree: Value,
    /// Declared binding output; normalized JSON rather than a typed model.
    pub bound: Value,
}
impl Parsed {
    /// Canonical tagged stage JSON, preserving UTF-8 byte and character offsets.
    pub fn canonical(&self) -> Value {
        let language = languages::stage_language(LANGUAGE);
        let renames = language
            .renames
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect();
        replay::dump_canonical(&self.tree, &self.parsed_input, &renames)
    }
}

/// The parg walker recurses per repetition item, and both the parsed tree
/// Value and its recursive Drop scale with it, so a long flat chain (the
/// normalized grammar parses one as a repetition) can exhaust a host
/// thread's machine stack before the grammar's recursion limit applies,
/// and a stack overflow inside a magnus/PyO3 call aborts the host. Parse
/// requests run on a dedicated thread with a large stack instead, and the
/// host-facing transports build and drop their envelopes inside that
/// task, the parsanol ruby-ffi `compile_program_on_big_stack` precedent.
/// wasm has no thread support and runs inline on its managed stack.
const BIG_STACK: usize = 256 * 1024 * 1024;

pub(crate) fn parse_on_big_stack<T, F>(task: F) -> Result<T, Error>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    #[cfg(target_arch = "wasm32")]
    return Ok(task());
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::thread::Builder::new()
            .stack_size(BIG_STACK)
            .spawn(task)
            .map_err(|_| Error::Resource("cannot start the parse worker"))?
            .join()
            .map_err(|_| Error::Resource("the parse worker panicked"))
    }
}

/// Reusable verified grammar and declared Rust bindings. Construction checks artifact checksums.
pub struct Parser {
    artifact: PargArtifact,
    bindings: PargBindingsArtifact,
    wrappers: Option<HashMap<String, String>>,
}
impl Parser {
    pub fn new() -> Result<Self, Error> {
        let artifact = PargArtifact::from_json(include_str!("../artifacts/umath.json"))?;
        let bindings = PargBindingsArtifact::from_json(
            include_str!("../artifacts/umath.bindings.rs.json"),
            Some("rs"),
        )?;
        let wrappers = Some(
            serde_json::from_value(
                serde_json::from_str::<Value>(include_str!("../artifacts/umath.wrappers.json"))
                    .map_err(Error::InvalidWrappers)?["wrappers"]
                    .clone(),
            )
            .map_err(Error::InvalidWrappers)?,
        );
        Ok(Self {
            artifact,
            bindings,
            wrappers,
        })
    }
    pub fn parse(&self, input: &str) -> Result<Parsed, Error> {
        self.parse_with_decimal(input, ".")
    }
    pub fn parse_with_decimal(&self, input: &str, decimal: &str) -> Result<Parsed, Error> {
        let input = input.to_owned();
        let decimal = decimal.to_owned();
        parse_on_big_stack(move || {
            Parser::new().and_then(|p| p.parse_with_decimal_inline(&input, &decimal))
        })
        .and_then(|parsed| parsed)
    }
    pub(crate) fn parse_with_decimal_inline(
        &self,
        input: &str,
        decimal: &str,
    ) -> Result<Parsed, Error> {
        self.parse_with_policy(
            input,
            decimal,
            parsanol::portable::parser::ParserCompatibility::Strict,
        )
    }
    /// Legacy stage policy, preserving the producer's diagnostic boundary.
    /// Error offsets refer to preprocessed input, like the raw Ruby producer.
    pub fn parse_legacy(&self, input: &str) -> Result<Parsed, Error> {
        self.parse_legacy_with_decimal(input, ".")
    }
    pub fn parse_legacy_with_decimal(&self, input: &str, decimal: &str) -> Result<Parsed, Error> {
        let input = input.to_owned();
        let decimal = decimal.to_owned();
        parse_on_big_stack(move || {
            Parser::new().and_then(|p| p.parse_legacy_with_decimal_inline(&input, &decimal))
        })
        .and_then(|parsed| parsed)
    }
    pub(crate) fn parse_legacy_with_decimal_inline(
        &self,
        input: &str,
        decimal: &str,
    ) -> Result<Parsed, Error> {
        self.parse_with_policy(
            input,
            decimal,
            parsanol::portable::parser::ParserCompatibility::Parslet,
        )
    }
    fn parse_with_policy(
        &self,
        input: &str,
        decimal: &str,
        policy: parsanol::portable::parser::ParserCompatibility,
    ) -> Result<Parsed, Error> {
        let lang = languages::stage_language(LANGUAGE);
        let entry = lang
            .decimal_entries
            .iter()
            .find(|(d, _)| *d == decimal)
            .map(|(_, e)| *e)
            .ok_or_else(|| Error::UnsupportedDecimal(decimal.to_string()))?;
        let parsed_input = match lang.preprocess {
            Some(preprocess) => preprocess(input).ok_or(Error::NoFormula)?,
            None => input.to_string(),
        };
        let shape = self
            .artifact
            .parse_shape_with_compatibility(entry, &parsed_input, policy)
            .or_else(|error| {
                if policy != parsanol::portable::parser::ParserCompatibility::Parslet
                    || !matches!(error, parsanol::parg::PargError::ParseWire { .. })
                {
                    return Err(error);
                }
                // The source Umath wrapper reruns refusals with Ruby Deepest.
                // Acceptance/tree selection always comes from the first pass.
                match self.artifact.parse_shape_with_reporter(
                    entry,
                    &parsed_input,
                    policy,
                    parsanol::portable::parser::FailureReporter::Deepest,
                ) {
                    Err(reported @ parsanol::parg::PargError::ParseWire { .. }) => Err(reported),
                    _ => Err(error),
                }
            })?;
        // Apply authoritative bindings even for the asciimath root mapping.
        let bound = self.bindings.apply(&self.artifact, entry, &shape)?;
        let tree = bound
            .get(lang.capture)
            .ok_or(Error::MissingCapture(lang.capture))?;
        let tree = lang.apply(tree, &parsed_input, self.wrappers.as_ref());
        Ok(Parsed {
            input: input.to_string(),
            parsed_input,
            decimal: decimal.to_string(),
            tree,
            bound,
        })
    }
}
pub fn parse(input: &str) -> Result<Parsed, Error> {
    Parser::new()?.parse(input)
}

/// Parse using the stage producer's explicit legacy raw policy.
pub fn parse_legacy(input: &str) -> Result<Parsed, Error> {
    Parser::new()?.parse_legacy(input)
}
