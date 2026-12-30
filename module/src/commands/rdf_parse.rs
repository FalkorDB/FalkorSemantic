//! `RDF.PARSE` checks RDF data without storing it.

use valkey_module::{Context, ValkeyError, ValkeyResult, ValkeyString};

use super::jsonld_contexts::Contexts;
use super::rdf_insert::{parse_base_option, parse_format_option, prepare_insert, RdfFormat};
use super::service::{can_block, run_in_thread, Slot, MAX_CHECKS};

/// Maximum size of data that is read in the main thread, while other clients wait
const MAX_BYTES_IN_MAIN_THREAD: usize = 16 * 1024;

/// `RDF.PARSE <data> [FORMAT <format>] [BASE <iri>]`
///
/// Returns `OK` if `RDF.INSERT` could read the data, or the error that it would give.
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

    if data.len() <= MAX_BYTES_IN_MAIN_THREAD {
        return check(data, format, base);
    }
    if !can_block(ctx) {
        return Err(ValkeyError::String(format!(
            "RDF.PARSE reads at most {MAX_BYTES_IN_MAIN_THREAD} bytes in a transaction or script"
        )));
    }
    let slot = Slot::for_check().ok_or_else(|| {
        ValkeyError::String(format!(
            "{MAX_CHECKS} RDF.PARSE commands are running. Try again later"
        ))
    })?;
    let (data, base) = (data.to_owned(), base.map(str::to_owned));
    run_in_thread(ctx, "RDF.PARSE", slot, move |_| {
        check(&data, format, base.as_deref())
    })
}

fn check(data: &str, format: Option<RdfFormat>, base: Option<&str>) -> ValkeyResult {
    let contexts = Contexts::available();
    let result = prepare_insert(
        data,
        format.unwrap_or_else(|| RdfFormat::detect(data)),
        format.is_none(),
        base,
        None,
        &contexts,
    );
    match result {
        Ok(_) => Ok("OK".into()),
        // The command has no key whose permissions could allow requests to other servers.
        Err(error) if contexts.needs_download() => Err(ValkeyError::String(format!(
            "{error}. RDF.PARSE does not fetch JSON-LD contexts"
        ))),
        Err(error) => Err(ValkeyError::String(error)),
    }
}
