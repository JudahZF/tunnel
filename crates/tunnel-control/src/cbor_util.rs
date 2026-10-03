//! Decode helpers for the PTP domain, a CDDL constraint that the minicbor
//! derive cannot express. The derive calls them through `decode_with`. The
//! general helpers (sizes, non-empty arrays) are in `tunnel_types::cbor`.

use minicbor::decode::{self, Decoder};
use tunnel_types::constants::PTP_DOMAIN_MAX;

/// Decodes a PTP domainNumber. The CDDL type is `u8`, and 02 section 5
/// limits it to 0 to 127, so a larger value does not match the schema.
pub(crate) fn ptp_domain(d: &mut Decoder<'_>, _: &mut impl Sized) -> Result<u8, decode::Error> {
    let position = d.position();
    let domain = d.u8()?;
    if domain <= PTP_DOMAIN_MAX {
        Ok(domain)
    } else {
        Err(decode::Error::message("PTP domain is above 127").at(position))
    }
}

/// Decodes an optional PTP domainNumber (see [`ptp_domain`]).
pub(crate) fn some_ptp_domain(
    d: &mut Decoder<'_>,
    ctx: &mut impl Sized,
) -> Result<Option<u8>, decode::Error> {
    ptp_domain(d, ctx).map(Some)
}
