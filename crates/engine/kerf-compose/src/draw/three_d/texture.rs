//! A mesh's own colors: the picture a glTF material lays over its part.
//!
//! A picture in a glTF file is a PNG or a JPEG (or a WebP, by an extension), in the file's bytes
//! or beside it. libav decodes it from its bytes, with no container to open. It is kept as it
//! was written, eight bits a channel (sRGB RGB + linear alpha), with each smaller size of it made
//! once by halving in linear light, so that a part far from the camera reads a size near its own
//! and does not shimmer as it moves.

use ffmpeg_next as ffmpeg;

/// The widest a picture is kept: one wider is kept from its first smaller size that is not.
const WIDEST: usize = 4096;

/// What a picture does past its edges, one way.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Wrap {
    Repeat,
    Mirror,
    Clamp,
}

impl Wrap {
    /// As glTF's sampler numbers it.
    pub(super) fn of(told: Option<u64>) -> Self {
        match told {
            Some(33071) => Self::Clamp,
            Some(33648) => Self::Mirror,
            _ => Self::Repeat,
        }
    }

    /// Compact 2-bit code read by `depth.wgsl::raster_wrap`.
    fn code(self) -> u32 {
        match self {
            Self::Repeat => 0,
            Self::Mirror => 1,
            Self::Clamp => 2,
        }
    }

    /// Which of `size` texels texel `at` is.
    fn within(self, at: i64, size: usize) -> usize {
        let size = size as i64;
        (match self {
            Self::Clamp => at.clamp(0, size - 1),
            Self::Repeat => at.rem_euclid(size),
            Self::Mirror => {
                let twice = at.rem_euclid(size * 2);
                if twice < size {
                    twice
                } else {
                    size * 2 - 1 - twice
                }
            }
        }) as usize
    }
}

/// Pack horizontal and vertical wrap modes into 4 bits (`u | (v << 2)`) for GPU sampling.
pub(super) fn wrap_bits(wrap: [Wrap; 2]) -> u32 {
    wrap[0].code() | (wrap[1].code() << 2)
}

struct Level {
    width: usize,
    height: usize,
    /// Red, green, blue (sRGB u8 as the file had them), and linear alpha (u8).
    px: Vec<[u8; 4]>,
}

impl Level {
    fn linear(&self, x: usize, y: usize) -> [f32; 3] {
        let table = kerf_draw::color::decode_table();
        let p = self.px[y * self.width + x];
        [
            table[p[0] as usize],
            table[p[1] as usize],
            table[p[2] as usize],
        ]
    }

    /// Half the size, each texel the mean of the four it covers, in linear light.
    ///
    /// Fully opaque 2×2 quads (`a == 255`) execute exact unweighted linear RGB averaging (bit-
    /// identical to RGB-only mipmaps); partially transparent quads use linear-alpha premultiplied
    /// averaging so transparent neighbors do not bleed dark fringes into cut-out silhouettes.
    fn halved(&self) -> Self {
        let (width, height) = ((self.width / 2).max(1), (self.height / 2).max(1));
        let mut px = Vec::with_capacity(width * height);
        for y in 0..height {
            for x in 0..width {
                let coords = [(0, 0), (1, 0), (0, 1), (1, 1)].map(|(dx, dy)| {
                    (
                        (x * 2 + dx).min(self.width - 1),
                        (y * 2 + dy).min(self.height - 1),
                    )
                });
                let alphas = coords.map(|(cx, cy)| self.px[cy * self.width + cx][3]);
                if alphas == [255, 255, 255, 255] {
                    let mut sum = [0.0f32; 3];
                    for (cx, cy) in coords {
                        let texel = self.linear(cx, cy);
                        for (sum, channel) in sum.iter_mut().zip(texel) {
                            *sum += channel * 0.25;
                        }
                    }
                    let [r, g, b] = sum.map(kerf_draw::color::encode);
                    px.push([r, g, b, 255]);
                } else {
                    let mut premul = [0.0f32; 3];
                    let mut plain = [0.0f32; 3];
                    let mut sum_a = 0.0f32;
                    for ((cx, cy), a_u8) in coords.into_iter().zip(alphas) {
                        let texel = self.linear(cx, cy);
                        let a = f32::from(a_u8) * (1.0 / 255.0);
                        sum_a += a * 0.25;
                        for c in 0..3 {
                            premul[c] += texel[c] * a * 0.25;
                            plain[c] += texel[c] * 0.25;
                        }
                    }
                    let rgb = if sum_a > 1e-6 {
                        premul.map(|v| kerf_draw::color::encode(v / sum_a))
                    } else {
                        plain.map(kerf_draw::color::encode)
                    };
                    let a_out = (sum_a.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    px.push([rgb[0], rgb[1], rgb[2], a_out]);
                }
            }
        }
        Self { width, height, px }
    }

    /// The color at `u` and `v`, shares of the picture from its top left, between the four
    /// texels nearest.
    fn at(&self, u: f64, v: f64, wrap: [Wrap; 2]) -> [f32; 3] {
        let (x, y) = (u * self.width as f64 - 0.5, v * self.height as f64 - 0.5);
        let (left, top) = (x.floor(), y.floor());
        let (right_share, bottom_share) = ((x - left) as f32, (y - top) as f32);
        let column = |by: i64| wrap[0].within(left as i64 + by, self.width);
        let row = |by: i64| wrap[1].within(top as i64 + by, self.height);
        let (a, b, c, d) = (
            self.linear(column(0), row(0)),
            self.linear(column(1), row(0)),
            self.linear(column(0), row(1)),
            self.linear(column(1), row(1)),
        );
        [0, 1, 2].map(|channel| {
            let upper = a[channel] + (b[channel] - a[channel]) * right_share;
            let lower = c[channel] + (d[channel] - c[channel]) * right_share;
            upper + (lower - upper) * bottom_share
        })
    }
}

/// A picture and its smaller sizes, the largest first.
pub(super) struct Texture {
    levels: Vec<Level>,
}

impl Texture {
    /// The picture in `bytes`: a PNG, a JPEG, or a WebP file's.
    pub(super) fn read(bytes: &[u8]) -> Result<Self, String> {
        let (width, height, rgba) = decoded(bytes)?;
        Ok(Self::of(width, height, &rgba))
    }

    /// The picture `rgba`, four bytes a texel from the top left.
    pub(super) fn of(width: usize, height: usize, rgba: &[u8]) -> Self {
        let mut level = Level {
            width,
            height,
            px: rgba.as_chunks::<4>().0.to_vec(),
        };
        while level.width > WIDEST || level.height > WIDEST {
            level = level.halved();
        }
        let mut levels = vec![level];
        while levels
            .last()
            .is_some_and(|last| last.width > 1 || last.height > 1)
        {
            let next = levels[levels.len() - 1].halved();
            levels.push(next);
        }
        Self { levels }
    }

    /// How many texels across and down it is.
    pub(super) fn size(&self) -> (usize, usize) {
        (self.levels[0].width, self.levels[0].height)
    }

    /// Append this texture's mipmap pyramid descriptors (`[rel_texel_off, w, h, max_level]`)
    /// into `meta` and packed RGBA8 texels (`r | (g << 8) | (b << 16) | (a << 24)`) into
    /// `texels`, returning the entry index of mip level 0.
    pub(super) fn append_packed(&self, meta: &mut Vec<u32>, texels: &mut Vec<u32>) -> u32 {
        let first_level = (meta.len() / 4) as u32;
        let max_level = self.levels.len().saturating_sub(1) as u32;
        for level in &self.levels {
            let rel_off = texels.len() as u32;
            meta.extend_from_slice(&[rel_off, level.width as u32, level.height as u32, max_level]);
            texels.reserve(level.px.len());
            for &[r, g, b, a] in &level.px {
                texels.push(
                    u32::from(r)
                        | (u32::from(g) << 8)
                        | (u32::from(b) << 16)
                        | (u32::from(a) << 24),
                );
            }
        }
        first_level
    }

    /// Its color in linear light at `u` and `v`, read from the sizes either side of `level`:
    /// 0 is the picture as it is, and each one more is half the size.
    pub(super) fn at(&self, [u, v]: [f64; 2], level: f32, wrap: [Wrap; 2]) -> [f32; 3] {
        let level = level.clamp(0.0, (self.levels.len() - 1) as f32);
        let finer = level.floor() as usize;
        let share = level - finer as f32;
        let fine = self.levels[finer].at(u, v, wrap);
        if share <= 0.0 || finer + 1 >= self.levels.len() {
            return fine;
        }
        let coarse = self.levels[finer + 1].at(u, v, wrap);
        [0, 1, 2].map(|channel| fine[channel] + (coarse[channel] - fine[channel]) * share)
    }
}

/// A picture file's size and its texels, four bytes each from the top left.
fn decoded(bytes: &[u8]) -> Result<(usize, usize, Vec<u8>), String> {
    use ffmpeg::codec::Id;
    use ffmpeg::format::Pixel;
    use ffmpeg::software::scaling;

    crate::footage::init()?;
    let kind = if bytes.starts_with(b"\x89PNG") {
        Id::PNG
    } else if bytes.starts_with(b"\xff\xd8") {
        Id::MJPEG
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Id::WEBP
    } else {
        return Err("it is no PNG, JPEG, or WebP".into());
    };
    let failed = |error: ffmpeg::Error| error.to_string();
    let codec = ffmpeg::decoder::find(kind).ok_or("this libav has no decoder for it")?;
    let mut decoder = ffmpeg::codec::Context::new_with_codec(codec)
        .decoder()
        .open_as(codec)
        .and_then(|opened| opened.video())
        .map_err(failed)?;
    decoder
        .send_packet(&ffmpeg::Packet::copy(bytes))
        .map_err(failed)?;
    // Some decoders hold a frame until they are told there are no more. One not told says so
    // when it is asked for the frame, below.
    let _ = decoder.send_eof();
    let mut frame = ffmpeg::frame::Video::empty();
    decoder.receive_frame(&mut frame).map_err(failed)?;
    let (width, height) = (frame.width(), frame.height());
    if width == 0 || height == 0 {
        return Err("it is empty".into());
    }
    let mut scaler = scaling::Context::get(
        frame.format(),
        width,
        height,
        Pixel::RGBA,
        width,
        height,
        scaling::Flags::POINT,
    )
    .map_err(failed)?;
    let mut out = ffmpeg::frame::Video::empty();
    scaler.run(&frame, &mut out).map_err(failed)?;
    let (width, height) = (width as usize, height as usize);
    let (stride, data) = (out.stride(0), out.data(0));
    let mut rgba = Vec::with_capacity(width * height * 4);
    for row in 0..height {
        rgba.extend_from_slice(&data[row * stride..row * stride + width * 4]);
    }
    Ok((width, height, rgba))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alpha_is_preserved_in_packed_atlas_and_halved_without_dark_bleed() {
        // 2×2 RGBA texture: two fully opaque red texels + two fully transparent black texels.
        // Premultiplied linear averaging must keep mip 1 pure red with 50% alpha (`~128`),
        // not dark maroon from averaging transparent black into RGB!
        let rgba: Vec<u8> = vec![
            255, 0, 0, 255, // (0, 0) opaque red
            255, 0, 0, 255, // (1, 0) opaque red
            0, 0, 0, 0, // (0, 1) transparent black
            0, 0, 0, 0, // (1, 1) transparent black
        ];
        let tex = Texture::of(2, 2, &rgba);
        assert_eq!(tex.levels.len(), 2);
        let mut meta = Vec::new();
        let mut texels = Vec::new();
        let first = tex.append_packed(&mut meta, &mut texels);
        assert_eq!(first, 0);
        // 4 base texels + 1 mip-1 texel = 5 u32 words (zero extra bytes over RGB8).
        assert_eq!(texels.len(), 5);
        // Base texels carry exact alpha in top byte.
        assert_eq!(texels[0] >> 24, 255);
        assert_eq!(texels[2] >> 24, 0);
        // Mip 1 texel has half alpha (~128) and retains bright red (>250), zero dark fringe!
        let mip1 = texels[4];
        let (r1, g1, b1, a1) = (
            (mip1 & 255) as u8,
            ((mip1 >> 8) & 255) as u8,
            ((mip1 >> 16) & 255) as u8,
            (mip1 >> 24) as u8,
        );
        assert!(r1 >= 254 && g1 == 0 && b1 == 0, "mip1 RGB=({r1},{g1},{b1})");
        assert!(a1.abs_diff(128) <= 1, "mip1 alpha={a1}");

        // Opaque (a == 255) texture produces exact bit-identical RGB8 mip average with a=255.
        let opaque: Vec<u8> = vec![
            200, 100, 50, 255, 40, 220, 10, 255, 100, 60, 180, 255, 255, 0, 120, 255,
        ];
        let tex_op = Texture::of(2, 2, &opaque);
        let mut m2 = Vec::new();
        let mut t2 = Vec::new();
        tex_op.append_packed(&mut m2, &mut t2);
        let table = kerf_draw::color::decode_table();
        let expected_rgb = [0, 1, 2].map(|c| {
            let avg = (0..4)
                .map(|i| table[opaque[i * 4 + c] as usize] * 0.25)
                .sum::<f32>();
            kerf_draw::color::encode(avg)
        });
        let expected_word = u32::from(expected_rgb[0])
            | (u32::from(expected_rgb[1]) << 8)
            | (u32::from(expected_rgb[2]) << 16)
            | (255u32 << 24);
        assert_eq!(t2[4], expected_word);
    }
}
