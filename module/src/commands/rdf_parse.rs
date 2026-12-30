//! `RDF.PARSE` checks RDF data without storing it.

use valkey_module::{Context, ValkeyError, ValkeyResult, ValkeyString, ValkeyValue};

use super::jsonld_contexts::Contexts;
use super::rdf_insert::{parse_base_option, parse_format_option, read_statements, RdfFormat};
use super::service::{can_block, run_in_thread, Slot, MAX_CHECKS};

/// Maximum size of the data. The statements usually need 10 to 50 times as much memory, but 1,000 times
/// as much for a list of numbers.
const MAX_BYTES: usize = 1024 * 1024;

/// Maximum size of data that is read in the main thread, while other clients wait
const MAX_BYTES_IN_MAIN_THREAD: usize = 16 * 1024;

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

    if data.len() > MAX_BYTES {
        return Err(ValkeyError::String(format!(
            "RDF.PARSE reads at most {MAX_BYTES} bytes"
        )));
    }
    if data.len() <= MAX_BYTES_IN_MAIN_THREAD {
        // Contexts can be much larger than the data.
        let contexts = Contexts::none();
        let result = check(data, format, base, &contexts);
        if !contexts.needs_download() {
            return result.map_err(ValkeyError::String);
        }
    }
    if !can_block(ctx) {
        return Err(ValkeyError::String(format!(
            "In a transaction or script, RDF.PARSE reads at most {MAX_BYTES_IN_MAIN_THREAD} bytes \
             and no JSON-LD contexts of other documents"
        )));
    }
    let slot = Slot::for_check().ok_or_else(|| {
        ValkeyError::String(format!(
            "{MAX_CHECKS} RDF.PARSE commands are running. Try again later"
        ))
    })?;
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
    read_statements(data, format, is_detected, base, contexts).map(|_| "OK".into())
}
