//! Set `media-time` (vectors/README.md section 3.3): media time and PTP
//! time conversions (02 section 2.3, [TIME-01], [TIME-02]).

use serde::Serialize;
use tunnel_core::types::{MediaTime, PtpTimestamp, SampleRate};

use crate::format::{self, Of, Operation, Outcome, Rendered, Vector, VectorFile};

const SET: &str = "media-time";

/// 2^48 − 1: the largest 48-bit seconds value.
const MAX_SECONDS: u64 = PtpTimestamp::MAX_SECONDS;

/// `from-ptp`: m = s × R + ⌊ns × R / 10^9⌋.
#[derive(Serialize)]
struct FromPtp {
    seconds: u64,
    nanoseconds: u32,
    #[serde(serialize_with = "format::rate")]
    rate: SampleRate,
}

/// The `from-ptp` output.
#[derive(Serialize)]
struct Media {
    media_time: u64,
}

impl Operation for FromPtp {
    const OP: &'static str = "from-ptp";
    type Output = Outcome<Media>;

    fn run(&self) -> Outcome<Media> {
        PtpTimestamp::new(self.seconds, self.nanoseconds)
            .map_err(|_| "range")
            .and_then(|ptp| ptp.to_media_time(self.rate).map_err(|_| "overflow"))
            .map(|media| Media {
                media_time: media.0,
            })
            .into()
    }
}

/// `to-ptp`: instant(m), s = ⌊m / R⌋ and ns = ⌈(m mod R) × 10^9 / R⌉.
#[derive(Serialize)]
struct ToPtp {
    media_time: u64,
    #[serde(serialize_with = "format::rate")]
    rate: SampleRate,
}

/// The `to-ptp` output.
#[derive(Serialize)]
struct Ptp {
    seconds: u64,
    nanoseconds: u32,
}

impl Operation for ToPtp {
    const OP: &'static str = "to-ptp";
    type Output = Outcome<Ptp>;

    fn run(&self) -> Outcome<Ptp> {
        MediaTime(self.media_time)
            .instant(self.rate)
            .map(|ptp| Ptp {
                seconds: ptp.seconds(),
                nanoseconds: ptp.nanoseconds(),
            })
            .map_err(|_| "overflow")
            .into()
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum Case {
    FromPtp(Of<FromPtp>),
    ToPtp(Of<ToPtp>),
}

/// 1 790 000 000 s: the PTP time of the 02 section 2.3 examples.
const EXAMPLE_SECONDS: u64 = 1_790_000_000;

/// The `media-time` file.
pub(crate) fn generate() -> Rendered {
    use SampleRate::{Hz48000, Hz96000};

    let from_ptp = [
        ("96k-zero", "PTP time 0 at 96 kHz.", 0, 0, Hz96000),
        ("48k-zero", "PTP time 0 at 48 kHz.", 0, 0, Hz48000),
        (
            "96k-example-second",
            "The start of second 1790000000 at 96 kHz: on a sample boundary (02 section 2.3).",
            EXAMPLE_SECONDS,
            0,
            Hz96000,
        ),
        (
            "96k-before-sample-1",
            "10416 ns: just before sample 1, which starts at 10416.67 ns (02 section 2.3).",
            EXAMPLE_SECONDS,
            10_416,
            Hz96000,
        ),
        (
            "96k-after-sample-1",
            "10417 ns: the first whole nanosecond of sample 1 (02 section 2.3).",
            EXAMPLE_SECONDS,
            10_417,
            Hz96000,
        ),
        (
            "96k-before-sample-3",
            "31249 ns: just before sample 3, which starts at exactly 31250 ns.",
            EXAMPLE_SECONDS,
            31_249,
            Hz96000,
        ),
        (
            "96k-at-sample-3",
            "31250 ns: exactly the start of sample 3.",
            EXAMPLE_SECONDS,
            31_250,
            Hz96000,
        ),
        (
            "96k-after-sample-3",
            "31251 ns: just after the start of sample 3.",
            EXAMPLE_SECONDS,
            31_251,
            Hz96000,
        ),
        (
            "96k-half-second",
            "500000000 ns at 96 kHz (02 section 2.3).",
            EXAMPLE_SECONDS,
            500_000_000,
            Hz96000,
        ),
        (
            "96k-last-nanosecond",
            "999999999 ns: the last sample of the second at 96 kHz (02 section 2.3).",
            EXAMPLE_SECONDS,
            999_999_999,
            Hz96000,
        ),
        (
            "48k-example-second",
            "The start of second 1790000000 at 48 kHz (02 section 2.3).",
            EXAMPLE_SECONDS,
            0,
            Hz48000,
        ),
        (
            "48k-before-sample-1",
            "20833 ns: just before sample 1, which starts at 20833.33 ns.",
            EXAMPLE_SECONDS,
            20_833,
            Hz48000,
        ),
        (
            "48k-after-sample-1",
            "20834 ns: the first whole nanosecond of sample 1.",
            EXAMPLE_SECONDS,
            20_834,
            Hz48000,
        ),
        (
            "48k-before-sample-3",
            "62499 ns: just before sample 3, which starts at exactly 62500 ns.",
            EXAMPLE_SECONDS,
            62_499,
            Hz48000,
        ),
        (
            "48k-at-sample-3",
            "62500 ns: exactly the start of sample 3.",
            EXAMPLE_SECONDS,
            62_500,
            Hz48000,
        ),
        (
            "48k-after-sample-3",
            "62501 ns: just after the start of sample 3.",
            EXAMPLE_SECONDS,
            62_501,
            Hz48000,
        ),
        (
            "48k-half-second",
            "500000000 ns at 48 kHz (02 section 2.3).",
            EXAMPLE_SECONDS,
            500_000_000,
            Hz48000,
        ),
        (
            "48k-last-nanosecond",
            "999999999 ns: the last sample of the second at 48 kHz (02 section 2.3).",
            EXAMPLE_SECONDS,
            999_999_999,
            Hz48000,
        ),
        (
            "48k-largest-ptp-time",
            "The largest PTP time, (2^48 - 1 s, 999999999 ns), at 48 kHz. Every 48-bit s fits \
             (TIME-02).",
            MAX_SECONDS,
            999_999_999,
            Hz48000,
        ),
        (
            "96k-largest-ptp-time",
            "The largest PTP time at 96 kHz: m does not fit in 64 bits (TIME-02).",
            MAX_SECONDS,
            999_999_999,
            Hz96000,
        ),
        (
            "96k-largest-media-time",
            "(192153584101141 s, 162666666 ns) at 96 kHz: the last nanosecond of media time \
             2^64 - 1, the largest media time.",
            192_153_584_101_141,
            162_666_666,
            Hz96000,
        ),
        (
            "96k-first-overflow",
            "(192153584101141 s, 162666667 ns) at 96 kHz: m would be 2^64, one above the \
             largest (TIME-02).",
            192_153_584_101_141,
            162_666_667,
            Hz96000,
        ),
        (
            "96k-nanoseconds-out-of-range",
            "nanoseconds = 10^9 is out of range (TIME-01).",
            EXAMPLE_SECONDS,
            1_000_000_000,
            Hz96000,
        ),
        (
            "48k-seconds-out-of-range",
            "seconds = 2^48 does not fit the 48-bit field (TIME-01).",
            MAX_SECONDS + 1,
            0,
            Hz48000,
        ),
    ];
    let to_ptp = [
        ("96k-zero", "Media time 0 at 96 kHz.", 0, Hz96000),
        ("48k-zero", "Media time 0 at 48 kHz.", 0, Hz48000),
        (
            "96k-sample-1",
            "Sample 1 of second 1790000000 at 96 kHz starts at 10416.67 ns, so instant(m) is \
             10417 ns (02 section 2.3).",
            171_840_000_000_001,
            Hz96000,
        ),
        (
            "96k-sample-3",
            "Sample 3 of second 1790000000 at 96 kHz starts at exactly 31250 ns.",
            171_840_000_000_003,
            Hz96000,
        ),
        (
            "96k-half-second-plus-1",
            "Sample 48001 of second 1790000000 at 96 kHz (02 section 2.3).",
            171_840_000_048_001,
            Hz96000,
        ),
        (
            "96k-last-sample",
            "The last sample of second 1790000000 at 96 kHz (02 section 2.3).",
            171_840_000_095_999,
            Hz96000,
        ),
        (
            "48k-sample-1",
            "Sample 1 of second 1790000000 at 48 kHz starts at 20833.33 ns, so instant(m) is \
             20834 ns (02 section 2.3).",
            85_920_000_000_001,
            Hz48000,
        ),
        (
            "48k-last-sample",
            "The last sample of second 1790000000 at 48 kHz (02 section 2.3).",
            85_920_000_047_999,
            Hz48000,
        ),
        (
            "48k-largest-media-time",
            "m = 2^48 x 48000 - 1 at 48 kHz: s = 2^48 - 1, the largest that fits.",
            (MAX_SECONDS + 1) * 48_000 - 1,
            Hz48000,
        ),
        (
            "48k-seconds-overflow",
            "m = 2^48 x 48000 at 48 kHz: s = 2^48 does not fit in 48 bits (TIME-02).",
            (MAX_SECONDS + 1) * 48_000,
            Hz48000,
        ),
        (
            "48k-largest-u64",
            "m = 2^64 - 1 at 48 kHz: s does not fit in 48 bits (TIME-02).",
            u64::MAX,
            Hz48000,
        ),
        (
            "96k-largest-u64",
            "m = 2^64 - 1 at 96 kHz: every 64-bit m fits (TIME-02).",
            u64::MAX,
            Hz96000,
        ),
    ];

    let vectors = from_ptp
        .into_iter()
        .map(|(name, description, seconds, nanoseconds, rate)| {
            Case::FromPtp(Vector::new(
                format!("from-ptp-{name}"),
                description,
                FromPtp {
                    seconds,
                    nanoseconds,
                    rate,
                },
            ))
        })
        .chain(
            to_ptp
                .into_iter()
                .map(|(name, description, media_time, rate)| {
                    Case::ToPtp(Vector::new(
                        format!("to-ptp-{name}"),
                        description,
                        ToPtp { media_time, rate },
                    ))
                }),
        )
        .collect();

    VectorFile::new(SET, vectors).render()
}
