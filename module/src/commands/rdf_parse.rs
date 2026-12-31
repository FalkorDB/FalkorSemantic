//! `RDF.PARSE` checks RDF data without storing it.

use valkey_module::{Context, ValkeyError, ValkeyResult, ValkeyString, ValkeyValue};

use falkorsemantic_parser::formats::{check_limits, with_limits, DocumentLimits};

use super::jsonld_contexts::Contexts;
use super::rdf_insert::{
    parse_base_option, parse_format_option, read_statements, RdfFormat, Statements,
};
use super::scheduling::{can_block, run_in_thread, Slot, MAX_CHECKED_BYTES};

/// Maximum size of data that is read in the main thread, while other clients wait
const MAX_BYTES_IN_MAIN_THREAD: usize = 16 * 1024;

/// Maximum size of the terms of this data. A short document can have many statements, such as RDFa
/// with a statement for each pair of a property and an element.
const MAX_TERMS_IN_MAIN_THREAD: usize = 1024 * 1024;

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
        let (result, is_limit_reached) =
            check(data, format, base, &contexts, MAX_TERMS_IN_MAIN_THREAD);
        // Text in a JSON literal can look like a context, and is not needed.
        if !is_limit_reached && (result.is_ok() || !contexts.needs_download()) {
            return result.map_err(ValkeyError::String);
        }
    }
    if !can_block(ctx) {
        return Err(ValkeyError::String(format!(
            "In a transaction or script, RDF.PARSE reads at most {MAX_BYTES_IN_MAIN_THREAD} bytes \
             and {MAX_TERMS_IN_MAIN_THREAD} bytes of terms, and no JSON-LD contexts that are in other documents or copied very often"
        )));
    }
    let slot = Slot::for_check(size).ok_or(ValkeyError::Str(
        "Too many large RDF.PARSE commands are running. Try again later",
    ))?;
    let (data, base) = (data.to_owned(), base.map(str::to_owned));
    run_in_thread(ctx, "RDF.PARSE", slot, move |_| {
        let contexts = Contexts::available();
        let (result, is_limit_reached) =
            check(&data, format, base.as_deref(), &contexts, usize::MAX);
        if result.is_ok() && is_limit_reached {
            return Err(ValkeyError::Str(
                "The data is too large to detect its format. Set FORMAT",
            ));
        }
        result.map_err(|error| {
            // The command has no key whose permissions could allow requests to other servers.
            ValkeyError::String(if contexts.needs_download() {
                format!("{error}. RDF.PARSE does not fetch JSON-LD contexts")
            } else {
                error
            })
        })
    })
}

/// Also returns whether a limit was reached, so that the result can be wrong.
fn check(
    data: &str,
    format: Option<RdfFormat>,
    base: Option<&str>,
    contexts: &Contexts,
    term_bytes: usize,
) -> (Result<ValkeyValue, String>, bool) {
    let is_detected = format.is_none();
    let format = format.unwrap_or_else(|| RdfFormat::detect(data));
    let limits = DocumentLimits {
        term_bytes,
        statements: MAX_CHECKED_STATEMENTS,
    };
    let (statements, is_limit_reached) = check_limits(|| {
        with_limits(limits, || {
            read_statements(data, format, is_detected, base, contexts)
        })
    });
    let result = statements.and_then(|(statements, _)| count_statements(&statements));
    (result, is_limit_reached)
}

fn count_statements(statements: &Statements) -> Result<ValkeyValue, String> {
    let count = match statements {
        Statements::Triples(triples) => triples.len(),
        Statements::Quads(quads) => quads.len(),
    };
    // The reader of RDFa only has a limit for the size.
    if count > MAX_CHECKED_STATEMENTS {
        return Err("Parse error: The document has too many statements".into());
    }
    Ok("OK".into())
}
