use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Zero-dependency pure-Rust RIFF AVI-MJPEG video recorder.
/// Produces standard `.avi` files playable natively in Windows Media Player, VLC, and browsers.
pub struct AviMjpegRecorder {
    path: PathBuf,
    writer: BufWriter<File>,
    width: u32,
    height: u32,
    fps: u32,
    frame_count: u32,
    movi_list_pos: u64,
    movi_data_start: u64,
    index: Vec<(u32, u32)>, // (offset_from_movi_fourcc, length)
}

impl AviMjpegRecorder {
    pub fn create(path: impl AsRef<Path>, width: u32, height: u32, fps: u32) -> Result<Self, String> {
        let path_buf = path.as_ref().to_path_buf();
        let file = File::create(&path_buf).map_err(|e| format!("create avi failed: {e}"))?;
        let writer = BufWriter::new(file);
        let fps = fps.clamp(1, 120);

        // Write placeholder RIFF/AVI headers (patched on `finish`)
        let mut rec = Self {
            path: path_buf,
            writer,
            width,
            height,
            fps,
            frame_count: 0,
            movi_list_pos: 0,
            movi_data_start: 0,
            index: Vec::new(),
        };
        rec.write_headers(0, 0)?;
        rec.movi_list_pos = rec.writer.stream_position().map_err(|e| e.to_string())?;
        rec.writer.write_all(b"LIST").map_err(|e| e.to_string())?;
        rec.writer.write_all(&0u32.to_le_bytes()).map_err(|e| e.to_string())?;
        rec.writer.write_all(b"movi").map_err(|e| e.to_string())?;
        rec.movi_data_start = rec.writer.stream_position().map_err(|e| e.to_string())?;
        Ok(rec)
    }

    pub fn frame_count(&self) -> u32 {
        self.frame_count
    }

    pub fn push_jpeg(&mut self, jpeg: &[u8]) -> Result<(), String> {
        let pos = self.writer.stream_position().map_err(|e| e.to_string())?;
        // Offset relative to the `movi` FourCC (4 bytes before movi_data_start)
        let rel_offset = (pos - (self.movi_data_start - 4)) as u32;
        let len = jpeg.len() as u32;

        self.writer.write_all(b"00dc").map_err(|e| e.to_string())?;
        self.writer.write_all(&len.to_le_bytes()).map_err(|e| e.to_string())?;
        self.writer.write_all(jpeg).map_err(|e| e.to_string())?;
        if len % 2 == 1 {
            self.writer.write_all(&[0u8]).map_err(|e| e.to_string())?;
        }

        self.index.push((rel_offset, len));
        self.frame_count = self.frame_count.saturating_add(1);
        Ok(())
    }

    pub fn finish(mut self) -> Result<(PathBuf, u32), String> {
        let movi_end = self.writer.stream_position().map_err(|e| e.to_string())?;
        let movi_size = (movi_end - (self.movi_list_pos + 8)) as u32;

        // Write `idx1` chunk
        let idx_bytes = (self.index.len() * 16) as u32;
        self.writer.write_all(b"idx1").map_err(|e| e.to_string())?;
        self.writer.write_all(&idx_bytes.to_le_bytes()).map_err(|e| e.to_string())?;
        for &(offset, len) in &self.index {
            self.writer.write_all(b"00dc").map_err(|e| e.to_string())?;
            self.writer.write_all(&0x10u32.to_le_bytes()).map_err(|e| e.to_string())?; // AVIIF_KEYFRAME
            self.writer.write_all(&offset.to_le_bytes()).map_err(|e| e.to_string())?;
            self.writer.write_all(&len.to_le_bytes()).map_err(|e| e.to_string())?;
        }

        let file_end = self.writer.stream_position().map_err(|e| e.to_string())?;
        let riff_size = (file_end - 8) as u32;

        // Patch RIFF + hdrl headers
        self.writer.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        self.write_headers(riff_size, self.frame_count)?;

        // Patch LIST movi size
        self.writer
            .seek(SeekFrom::Start(self.movi_list_pos + 4))
            .map_err(|e| e.to_string())?;
        self.writer
            .write_all(&movi_size.to_le_bytes())
            .map_err(|e| e.to_string())?;

        self.writer.flush().map_err(|e| e.to_string())?;
        Ok((self.path, self.frame_count))
    }

    fn write_headers(&mut self, riff_size: u32, total_frames: u32) -> Result<(), String> {
        let w = &mut self.writer;
        let us_per_frame = 1_000_000u32 / self.fps.max(1);
        let max_bytes_per_sec = self.width * self.height * 3 * self.fps;
        let img_size = self.width * self.height * 3;

        // strl size: "strl"(4) + "strh"(8+56) + "strf"(8+40) = 116
        let strl_size: u32 = 4 + (8 + 56) + (8 + 40);
        // hdrl size: "hdrl"(4) + "avih"(8+56) + "LIST"(8+strl_size) = 192
        let hdrl_size: u32 = 4 + (8 + 56) + (8 + strl_size);

        // RIFF header
        w.write_all(b"RIFF").map_err(|e| e.to_string())?;
        w.write_all(&riff_size.to_le_bytes()).map_err(|e| e.to_string())?;
        w.write_all(b"AVI ").map_err(|e| e.to_string())?;

        // LIST hdrl
        w.write_all(b"LIST").map_err(|e| e.to_string())?;
        w.write_all(&hdrl_size.to_le_bytes()).map_err(|e| e.to_string())?;
        w.write_all(b"hdrl").map_err(|e| e.to_string())?;

        // avih (56 bytes)
        w.write_all(b"avih").map_err(|e| e.to_string())?;
        w.write_all(&56u32.to_le_bytes()).map_err(|e| e.to_string())?;
        w.write_all(&us_per_frame.to_le_bytes()).map_err(|e| e.to_string())?;
        w.write_all(&max_bytes_per_sec.to_le_bytes()).map_err(|e| e.to_string())?;
        w.write_all(&0u32.to_le_bytes()).map_err(|e| e.to_string())?; // padding granularity
        w.write_all(&0x10u32.to_le_bytes()).map_err(|e| e.to_string())?; // AVIF_HASINDEX
        w.write_all(&total_frames.to_le_bytes()).map_err(|e| e.to_string())?;
        w.write_all(&0u32.to_le_bytes()).map_err(|e| e.to_string())?; // initial frames
        w.write_all(&1u32.to_le_bytes()).map_err(|e| e.to_string())?; // streams
        w.write_all(&img_size.to_le_bytes()).map_err(|e| e.to_string())?;
        w.write_all(&self.width.to_le_bytes()).map_err(|e| e.to_string())?;
        w.write_all(&self.height.to_le_bytes()).map_err(|e| e.to_string())?;
        w.write_all(&[0u8; 16]).map_err(|e| e.to_string())?; // reserved

        // LIST strl
        w.write_all(b"LIST").map_err(|e| e.to_string())?;
        w.write_all(&strl_size.to_le_bytes()).map_err(|e| e.to_string())?;
        w.write_all(b"strl").map_err(|e| e.to_string())?;

        // strh (56 bytes)
        w.write_all(b"strh").map_err(|e| e.to_string())?;
        w.write_all(&56u32.to_le_bytes()).map_err(|e| e.to_string())?;
        w.write_all(b"vids").map_err(|e| e.to_string())?;
        w.write_all(b"MJPG").map_err(|e| e.to_string())?;
        w.write_all(&0u32.to_le_bytes()).map_err(|e| e.to_string())?; // flags
        w.write_all(&0u16.to_le_bytes()).map_err(|e| e.to_string())?; // priority
        w.write_all(&0u16.to_le_bytes()).map_err(|e| e.to_string())?; // language
        w.write_all(&0u32.to_le_bytes()).map_err(|e| e.to_string())?; // initial frames
        w.write_all(&1u32.to_le_bytes()).map_err(|e| e.to_string())?; // scale
        w.write_all(&self.fps.to_le_bytes()).map_err(|e| e.to_string())?; // rate
        w.write_all(&0u32.to_le_bytes()).map_err(|e| e.to_string())?; // start
        w.write_all(&total_frames.to_le_bytes()).map_err(|e| e.to_string())?; // length
        w.write_all(&img_size.to_le_bytes()).map_err(|e| e.to_string())?; // suggested buffer size
        w.write_all(&0u32.to_le_bytes()).map_err(|e| e.to_string())?; // quality
        w.write_all(&0u32.to_le_bytes()).map_err(|e| e.to_string())?; // sample size
        w.write_all(&0u16.to_le_bytes()).map_err(|e| e.to_string())?; // rcFrame.left
        w.write_all(&0u16.to_le_bytes()).map_err(|e| e.to_string())?; // rcFrame.top
        w.write_all(&(self.width as u16).to_le_bytes()).map_err(|e| e.to_string())?;
        w.write_all(&(self.height as u16).to_le_bytes()).map_err(|e| e.to_string())?;

        // strf (BITMAPINFOHEADER, 40 bytes)
        w.write_all(b"strf").map_err(|e| e.to_string())?;
        w.write_all(&40u32.to_le_bytes()).map_err(|e| e.to_string())?;
        w.write_all(&40u32.to_le_bytes()).map_err(|e| e.to_string())?; // biSize
        w.write_all(&(self.width as i32).to_le_bytes()).map_err(|e| e.to_string())?;
        w.write_all(&(self.height as i32).to_le_bytes()).map_err(|e| e.to_string())?;
        w.write_all(&1u16.to_le_bytes()).map_err(|e| e.to_string())?; // biPlanes
        w.write_all(&24u16.to_le_bytes()).map_err(|e| e.to_string())?; // biBitCount
        w.write_all(b"MJPG").map_err(|e| e.to_string())?; // biCompression
        w.write_all(&img_size.to_le_bytes()).map_err(|e| e.to_string())?;
        w.write_all(&0i32.to_le_bytes()).map_err(|e| e.to_string())?; // XPelsPerMeter
        w.write_all(&0i32.to_le_bytes()).map_err(|e| e.to_string())?; // YPelsPerMeter
        w.write_all(&0u32.to_le_bytes()).map_err(|e| e.to_string())?; // ClrUsed
        w.write_all(&0u32.to_le_bytes()).map_err(|e| e.to_string())?; // ClrImportant
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_avi_mjpeg_recorder() {
        let tmp = std::env::temp_dir().join("openmv_lite_test.avi");
        let mut rec = AviMjpegRecorder::create(&tmp, 80, 60, 20).unwrap();
        rec.push_jpeg(&[0xFF, 0xD8, 0x00, 0xFF, 0xD9]).unwrap();
        rec.push_jpeg(&[0xFF, 0xD8, 0x01, 0x02, 0xFF, 0xD9]).unwrap();
        let (path, count) = rec.finish().unwrap();
        assert_eq!(count, 2);
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"AVI ");
        assert!(bytes.windows(4).any(|w| w == b"idx1"));
        let _ = std::fs::remove_file(&path);
    }
}
