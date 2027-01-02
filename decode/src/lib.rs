//! Decodes H.264 with FFmpeg's libavcodec and scales the pictures with its libswscale. Both are
//! linked into the program; `decode.c` calls them.

#![warn(
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::unwrap_used
)]

use std::ffi::c_int;
use std::io;
use std::ops::Range;
use std::ptr::NonNull;

mod ffi {
    use std::ffi::c_int;

    #[repr(C)]
    pub struct Decoder([u8; 0]);
    /// FFmpeg's `AVFrame`.
    #[repr(C)]
    pub struct Frame([u8; 0]);

    unsafe extern "C" {
        pub fn decoder_new() -> *mut Decoder;
        pub fn decoder_free(decoder: *mut Decoder);
        pub fn decoder_decode(decoder: *mut Decoder, data: *const u8, size: c_int) -> *mut Frame;
        pub fn decoder_scale(
            decoder: *mut Decoder,
            picture: *const Frame,
            rgb: *mut u8,
            width: c_int,
            height: c_int,
            row: c_int,
            count: c_int,
        ) -> c_int;
        pub fn av_frame_free(frame: *mut *mut Frame);
    }
}

/// A decoded picture. The decoder can go on using it as a reference meanwhile.
pub struct Picture(NonNull<ffi::Frame>);

impl Drop for Picture {
    fn drop(&mut self) {
        // SAFETY: this is the only pointer to the frame, and it is not used again.
        unsafe { ffi::av_frame_free(&mut self.0.as_ptr()) }
    }
}

pub struct Decoder(NonNull<ffi::Decoder>);

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: this is the only pointer to the decoder, and it is not used again.
        unsafe { ffi::decoder_free(self.0.as_ptr()) }
    }
}

impl Decoder {
    pub fn new() -> io::Result<Decoder> {
        // SAFETY: it takes nothing.
        NonNull::new(unsafe { ffi::decoder_new() })
            .map(Decoder)
            .ok_or_else(|| io::Error::other("the H.264 decoder does not start"))
    }

    /// Decodes one access unit and returns its picture at once, whatever the order of showing. There
    /// is none for a unit that is not usable, which FFmpeg logs.
    pub fn decode(&mut self, unit: &[u8]) -> Option<Picture> {
        let size = c_int::try_from(unit.len()).ok()?;
        // SAFETY: `unit` has `size` bytes, which are copied.
        NonNull::new(unsafe { ffi::decoder_decode(self.0.as_ptr(), unit.as_ptr(), size) })
            .map(Picture)
    }

    /// Scales a picture and writes some rows of it to their place in the RGB24 image `rgb`, which is
    /// `width` pixels wide. The rows must start and end at even numbers, because two rows of a
    /// picture share one row of colour.
    pub fn scale(
        &mut self,
        picture: &Picture,
        rgb: &mut [u8],
        width: usize,
        rows: Range<usize>,
    ) -> io::Result<()> {
        let height = rgb.len() / (3 * width);
        assert!(rows.start <= rows.end && rows.end <= height);
        let [width, height, row, count] =
            [width, height, rows.start, rows.len()].map(|number| number as c_int);
        // SAFETY: `rgb` has 3 * width * height bytes, and the rows are among them.
        let error = unsafe {
            ffi::decoder_scale(
                self.0.as_ptr(),
                picture.0.as_ptr(),
                rgb.as_mut_ptr(),
                width,
                height,
                row,
                count,
            )
        };
        if error < 0 {
            return Err(io::Error::other(format!("scaling failed: {error}")));
        }
        Ok(())
    }
}
