//! The device formats this crate reads and writes, each as the `tutti_buffers` format its
//! values convert through.

use cpal::Sample as _;
use tutti_buffers::{Sample, SampleFormat};

/// A value of a device's buffer.
pub(crate) trait DeviceSample: cpal::SizedSample + Send + 'static {
    /// The format with the same values.
    type Value: Sample;

    fn from_value(value: Self::Value) -> Self;

    fn to_value(self) -> Self::Value;
}

macro_rules! impl_same_type {
    ($($t:ty),*) => {$(
        impl DeviceSample for $t {
            type Value = $t;

            fn from_value(value: $t) -> Self {
                value
            }

            fn to_value(self) -> $t {
                self
            }
        }
    )*};
}

impl_same_type!(i8, i16, i32, u8, u16, u32, f32, f64);

// cpal's 24 bits are in an `i32`, tutti's in three bytes.
impl DeviceSample for cpal::I24 {
    type Value = tutti_buffers::I24;

    fn from_value(value: tutti_buffers::I24) -> Self {
        // Both ranges are -2^23..2^23.
        cpal::I24::new(value.get()).unwrap_or(cpal::I24::EQUILIBRIUM)
    }

    fn to_value(self) -> tutti_buffers::I24 {
        // Both ranges are -2^23..2^23.
        tutti_buffers::I24::new(self.inner()).unwrap_or(tutti_buffers::I24::ZERO)
    }
}

/// Something done with the Rust type of a device format.
pub(crate) trait FormatVisitor {
    type Output;

    fn visit<D: DeviceSample>(self) -> Self::Output;
}

/// Returns the format with the same values as cpal's `format`, or `None` for one with none: the
/// 24-bit unsigned, the 64-bit integers and DSD.
pub(crate) const fn from_cpal(format: cpal::SampleFormat) -> Option<SampleFormat> {
    Some(match format {
        cpal::SampleFormat::I8 => SampleFormat::I8,
        cpal::SampleFormat::I16 => SampleFormat::I16,
        cpal::SampleFormat::I24 => SampleFormat::I24,
        cpal::SampleFormat::I32 => SampleFormat::I32,
        cpal::SampleFormat::U8 => SampleFormat::U8,
        cpal::SampleFormat::U16 => SampleFormat::U16,
        cpal::SampleFormat::U32 => SampleFormat::U32,
        cpal::SampleFormat::F32 => SampleFormat::F32,
        cpal::SampleFormat::F64 => SampleFormat::F64,
        _ => return None,
    })
}

/// Calls `visitor` with cpal's type of `format`, or returns `None` if it has none.
pub(crate) fn visit_format<W: FormatVisitor>(
    format: SampleFormat,
    visitor: W,
) -> Option<W::Output> {
    Some(match format {
        SampleFormat::I8 => visitor.visit::<i8>(),
        SampleFormat::I16 => visitor.visit::<i16>(),
        SampleFormat::I24 => visitor.visit::<cpal::I24>(),
        SampleFormat::I32 => visitor.visit::<i32>(),
        SampleFormat::U8 => visitor.visit::<u8>(),
        SampleFormat::U16 => visitor.visit::<u16>(),
        SampleFormat::U32 => visitor.visit::<u32>(),
        SampleFormat::F32 => visitor.visit::<f32>(),
        SampleFormat::F64 => visitor.visit::<f64>(),
        _ => return None,
    })
}
