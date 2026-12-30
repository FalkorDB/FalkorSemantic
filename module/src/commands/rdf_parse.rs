//! `RDF.PARSE` checks RDF data without storing it.

use valkey_module::{Context, ValkeyError, ValkeyResult, ValkeyString, ValkeyValue};

use falkorsemantic_parser::formats::{with_limits, DocumentLimits};

use super::jsonld_contexts::Contexts;
use super::rdf_insert::{parse_base_option, parse_format_option, read_statements, RdfFormat};
use super::service::{can_block, run_in_thread, Slot, MAX_CHECKED_BYTES};

/// Maximum size of data that is read in the main thread, while other clients wait
const MAX_BYTES_IN_MAIN_THREAD: usize = 16 * 1024;

/// Maximum number of statements. Data with more has less than 6 bytes for each, such as a list of
/// digits, and needs the most memory for its size.
const MAX_CHECKED_STATEMENTS: usize = 200_000;

/// `RDF.PARSE <data> [FORMAT <format>] [BASE <iri>]`
///
/// Returns `OK` if `RDF.INSERT` could read the data, or the error that it would give. Limits for
/// writing are not checked.
pub fn rdf_parse(ctx: &Context, args: Vec<ValkeyString>) -> ValkeyResult {
    let mut args = args.iter().skip(1);
    let data = args.next().ok_or(ValkeyError::WrongArity)?;
    let data = data
        .try_as_str()
        .map_err(|_| ValkeyError::Str("Invalid data"))?;
    let (mut format, mut base) = (None, None);
    while let Some(arg) = args.next() {
        let arg = arg
            .try_as_str()
            .map_err(|_| ValkeyError::Str("Invalid argument"))?;
        match arg.to_uppercase().as_str() {
            "FORMAT" => format = Some(parse_format_option(args.next())?),
            "BASE" => base = Some(parse_base_option(args.next())?),
            _ => return Err(ValkeyError::String(format!("Unknown argument: {arg}"))),
        }
    }

    // Each relative IRI can repeat the base IRI.
    let size = data.len() + base.map_or(0, str::len);
    if size > MAX_CHECKED_BYTES {
        return Err(ValkeyError::String(format!(
            "RDF.PARSE reads at most {MAX_CHECKED_BYTES} bytes"
        )));
    }
    if size <= MAX_BYTES_IN_MAIN_THREAD {
        // Contexts can be much larger than the data.
        let contexts = Contexts::none();
        let result = check(data, format, base, &contexts);
        // Text in a JSON literal can look like a context, and is not needed.
        if result.is_ok() || !contexts.needs_download() {
            return result.map_err(ValkeyError::String);
        }
    }
    if !can_block(ctx) {
        return Err(ValkeyError::String(format!(
            "In a transaction or script, RDF.PARSE reads at most {MAX_BYTES_IN_MAIN_THREAD} bytes \
             and no JSON-LD contexts of other documents"
        )));
    }
    let slot = Slot::for_check(size).ok_or(ValkeyError::Str(
        "Too many large RDF.PARSE commands are running. Try again later",
    ))?;
    let (data, base) = (data.to_owned(), base.map(str::to_owned));
    run_in_thread(ctx, "RDF.PARSE", slot, move |_| {
        let contexts = Contexts::available();
        check(&data, format, base.as_deref(), &contexts).map_err(|error| {
            // The command has no key whose permissions could allow requests to other servers.
            ValkeyError::String(if contexts.needs_download() {
                format!("{error}. RDF.PARSE does not fetch JSON-LD contexts")
            } else {
                error
            })
        })
    })
}

fn check(
    data: &str,
    format: Option<RdfFormat>,
    base: Option<&str>,
    contexts: &Contexts,
) -> Result<ValkeyValue, String> {
    let is_detected = format.is_none();
    let format = format.unwrap_or_else(|| RdfFormat::detect(data));
    let limits = DocumentLimits {
        term_bytes: usize::MAX,
        statements: MAX_CHECKED_STATEMENTS,
    };
    with_limits(limits, || {
        read_statements(data, format, is_detected, base, contexts).map(|_| "OK".into())
    })
}
