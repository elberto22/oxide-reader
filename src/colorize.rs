//! AI colorizing with a user-chosen ONNX model (like OpenComic's "custom models").
//!
//! Expected model: one image input, NCHW float32 with 1 (grayscale) or 3 (RGB) channels,
//! one output with 3 channels (RGB). Values may be 0..1, -1..1 or 0..255; detected automatically.

use anyhow::{Context, Result, anyhow, bail};
use image::{RgbaImage, imageops::FilterType};
use ort::{session::Session, value::{Tensor, ValueType}};
use std::{path::Path, sync::OnceLock};

pub struct Colorizer {
    session: Session,
    channels: usize,
    /// Fixed input size if the model requires one.
    fixed: Option<(u32, u32)>,
}

fn env() -> Result<&'static ort::environment::Environment> {
    static ENV: OnceLock<std::result::Result<ort::environment::Environment, String>> = OnceLock::new();
    ENV.get_or_init(|| ort::init().with_name("oxide-reader").build().map_err(|e| e.to_string()))
        .as_ref()
        .map_err(|e| anyhow!("ONNX Runtime failed to start: {e}"))
}

impl Colorizer {
    pub fn load(model: &Path) -> Result<Colorizer> {
        let session = Session::builder(env()?)?.commit_from_file(model).context("Could not load the model file")?;
        let (channels, fixed) = match session.inputs().first().map(|i| i.dtype()) {
            Some(ValueType::Tensor { shape, .. }) if shape.len() == 4 => {
                let c = shape[1];
                let fixed = (shape[2] > 0 && shape[3] > 0).then(|| (shape[3] as u32, shape[2] as u32));
                (if c == 3 { 3 } else { 1 }, fixed)
            }
            _ => bail!("Unsupported model: expected an image input shaped [1, C, H, W]"),
        };
        Ok(Colorizer { session, channels, fixed })
    }

    pub fn run(&mut self, img: &RgbaImage) -> Result<RgbaImage> {
        let (ow, oh) = img.dimensions();
        // Free-size models: keep under ~1MP and a multiple of 32, which most conv nets need.
        let (w, h) = self.fixed.unwrap_or_else(|| {
            let s = (1_000_000.0 / (ow * oh) as f32).sqrt().min(1.0);
            let r = |v: u32| (((v as f32 * s) as u32 / 32).max(1)) * 32;
            (r(ow), r(oh))
        });
        let small = image::imageops::resize(img, w, h, FilterType::Triangle);
        let plane = (w * h) as usize;
        let mut data = vec![0f32; self.channels * plane];
        for (i, p) in small.pixels().enumerate() {
            if self.channels == 3 {
                for c in 0..3 {
                    data[c * plane + i] = p[c] as f32 / 255.0;
                }
            } else {
                data[i] = (0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32) / 255.0;
            }
        }
        let input = Tensor::from_array(([1usize, self.channels, h as usize, w as usize], data))?;
        let outputs = self.session.run(ort::inputs![input])?;
        let (shape, out) = outputs[0].try_extract_tensor::<f32>()?;
        if shape.len() != 4 || shape[1] != 3 {
            bail!("Unsupported model: output must be [1, 3, H, W], got {:?}", &shape[..]);
        }
        let (oh2, ow2) = (shape[2] as u32, shape[3] as u32);
        let plane = (ow2 * oh2) as usize;
        let (lo, hi) = out.iter().fold((f32::MAX, f32::MIN), |(a, b), &v| (a.min(v), b.max(v)));
        let to_byte = |v: f32| -> u8 {
            let n = if hi > 1.5 { v / 255.0 } else if lo < -0.1 { (v + 1.0) / 2.0 } else { v };
            (n.clamp(0.0, 1.0) * 255.0).round() as u8
        };
        let colored = RgbaImage::from_fn(ow2, oh2, |x, y| {
            let i = (y * ow2 + x) as usize;
            image::Rgba([to_byte(out[i]), to_byte(out[plane + i]), to_byte(out[2 * plane + i]), 255])
        });
        Ok(image::imageops::resize(&colored, ow, oh, FilterType::CatmullRom))
    }
}
