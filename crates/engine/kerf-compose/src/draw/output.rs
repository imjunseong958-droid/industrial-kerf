//! A program's frames as they leave it: kept in memory and on disk by a number for all they are
//! drawn from ([`Drawing::frame_key`]), one clip alone untouched given as decoded, drawn on the GPU
//! where it can draw them and else on the CPU, and brought out of linear light, at 8 bits or 16,
//! a depth pass stretched to its own nearest and farthest and a matte made of an ids pass.

use super::*;

/// A motion pass's picture with every pixel a thing's or nothing's. One that things cover half
/// of or more says how far they go, as if they covered it all, and one they cover less of says
/// nothing: left as it is drawn, a pixel part covered over nothing is a darker color, which reads
/// as something going up and to the left.
fn whole_or_nothing(image: &mut Image) {
    image.px.par_chunks_mut(4).for_each(|pixel| {
        let covered = pixel[3];
        if covered >= 0.5 {
            for channel in &mut pixel[..3] {
                *channel /= covered;
            }
            pixel[3] = 1.0;
        } else {
            pixel.fill(0.0);
        }
    });
}

/// A frame being drawn, which the drawings that share their work are told the drawing is done
/// with once it is, whichever way it was drawn ([`Drawing::done_with`]).
struct DoneWith<'a>(&'a Drawing, Time);

impl Drop for DoneWith<'_> {
    fn drop(&mut self) {
        self.0.done_with(self.1);
    }
}

impl Drawing {
    /// The picture at sequence time `at` over black, at `scale` of the
    /// canvas (1 is full size).
    pub fn frame(&self, at: Time, scale: f64) -> Frame {
        let _done = DoneWith(self, at);
        let key = (self.keep_frames || self.disk.is_some())
            .then(|| self.frame_key(at, scale))
            .flatten();
        let kept = key.filter(|_| self.keep_frames);
        if let Some(frame) = kept.and_then(frames::get) {
            return frame;
        }
        let on_disk = self.disk_key(key, at, scale);
        if let Some((disk, key)) = self.disk.as_ref().zip(on_disk)
            && let Some(frame) = disk.get(key, false)
        {
            if let Some(kept) = kept {
                frames::put(kept, frame.clone());
            }
            return frame;
        }
        let frame = self.draw_frame(at, scale);
        if let Some(kept) = kept {
            frames::put(kept, frame.clone());
        }
        if let Some((disk, key)) = self.disk.as_ref().zip(on_disk) {
            disk.put(key, false, frame.clone());
        }
        frame
    }

    /// See [`Compositor::flush_frames`](crate::Compositor::flush_frames).
    pub fn flush_frames(&self) {
        if let Some(disk) = &self.disk {
            disk.flush();
        }
    }

    /// A frame's key on disk: longer than in memory, since it stays longer and there are more.
    pub(super) fn disk_key(&self, key: Option<u64>, at: Time, scale: f64) -> Option<u128> {
        self.disk.as_ref()?;
        let first = key?;
        let mut hash = DefaultHasher::new();
        first.hash(&mut hash);
        scale.clamp(1.0 / 16.0, 1.0).to_bits().hash(&mut hash);
        self.hdr.as_ref().map(|output| output.pq).hash(&mut hash);
        self.hash_sequence(&mut hash, 0, at)?;
        Some(u128::from(first) << 64 | u128::from(hash.finish()))
    }

    /// See [`Compositor::frame16`](crate::Compositor::frame16).
    pub fn frame16(&self, at: Time, scale: f64) -> Frame {
        let _done = DoneWith(self, at);
        let key = self
            .disk
            .is_some()
            .then(|| self.frame_key(at, scale))
            .flatten();
        let on_disk = self.disk_key(key, at, scale);
        if let Some((disk, key)) = self.disk.as_ref().zip(on_disk)
            && let Some(frame) = disk.get(key, true)
        {
            return frame;
        }
        let frame = self.draw_frame16(at, scale);
        if let Some((disk, key)) = self.disk.as_ref().zip(on_disk) {
            disk.put(key, true, frame.clone());
        }
        frame
    }

    /// Draw a single frame encoded according to `output` (`Rgba8`, `Rgba16`, `Grey16`, or `Grey10`).
    pub fn frame_as(&self, at: Time, scale: f64, output: PassOutput) -> Frame {
        match output {
            PassOutput::Rgba8 => self.frame(at, scale),
            PassOutput::Rgba16 => self.frame16(at, scale),
            PassOutput::Grey16 | PassOutput::Grey10 => {
                let ten_bit = output == PassOutput::Grey10;
                let _done = DoneWith(self, at);
                let key = self
                    .disk
                    .is_some()
                    .then(|| self.frame_key(at, scale))
                    .flatten();
                let on_disk = self.disk_key(key, at, scale);
                if let Some((disk, dkey)) = self.disk.as_ref().zip(on_disk)
                    && let Some(rgba16) = disk.get(dkey, true)
                {
                    return Frame {
                        width: rgba16.width,
                        height: rgba16.height,
                        rgba: rgba16_to_grey(&rgba16.rgba, ten_bit),
                    };
                }
                let clamped = scale.clamp(1.0 / 16.0, 1.0);
                if let Some(frame) = self.gpu_frame_grey(at, clamped, ten_bit) {
                    return frame;
                }
                let rgba16 = self.draw_frame16(at, clamped);
                Frame {
                    width: rgba16.width,
                    height: rgba16.height,
                    rgba: rgba16_to_grey(&rgba16.rgba, ten_bit),
                }
            }
        }
    }

    /// Draw multiple passes of a sequence simultaneously at `(at, scale)` with per-pass pixel
    /// encoding `outputs`, sharing one GPU frame, one 3D scene setup, one lock-free tile-binned
    /// mesh grid (`BinnedMeshes`), and one command submission + readback across all GPU-eligible
    /// passes (deriving `Pass::Relative` from `Pass::Depth` and mattes from `Pass::Ids` without
    /// extra GPU passes).
    pub fn draw_passes_as(
        drawings: &[&Drawing],
        outputs: &[PassOutput],
        at: Time,
        scale: f64,
    ) -> Vec<Frame> {
        assert_eq!(drawings.len(), outputs.len());
        if drawings.is_empty() {
            return Vec::new();
        }
        if drawings.len() == 1 {
            return vec![drawings[0].frame_as(at, scale, outputs[0])];
        }
        let _dones: Vec<DoneWith<'_>> = drawings.iter().map(|d| DoneWith(d, at)).collect();
        let mut out: Vec<Option<Frame>> = vec![None; drawings.len()];
        let mut keys: Vec<(Option<u64>, Option<u128>)> = Vec::with_capacity(drawings.len());
        let mut missing_idx: Vec<usize> = Vec::with_capacity(drawings.len());
        for (i, (d, &fmt)) in drawings.iter().zip(outputs).enumerate() {
            let sixteen = !matches!(fmt, PassOutput::Rgba8);
            let key = if sixteen {
                d.disk.is_some().then(|| d.frame_key(at, scale)).flatten()
            } else {
                (d.keep_frames || d.disk.is_some())
                    .then(|| d.frame_key(at, scale))
                    .flatten()
            };
            let kept = (!sixteen)
                .then_some(key)
                .flatten()
                .filter(|_| d.keep_frames);
            if let Some(frame) = kept.and_then(frames::get) {
                out[i] = Some(frame);
                keys.push((kept, None));
                continue;
            }
            let on_disk = d.disk_key(key, at, scale);
            if let Some((disk, dkey)) = d.disk.as_ref().zip(on_disk)
                && let Some(cached) = disk.get(dkey, sixteen)
            {
                let frame = match fmt {
                    PassOutput::Grey16 => Frame {
                        width: cached.width,
                        height: cached.height,
                        rgba: rgba16_to_grey(&cached.rgba, false),
                    },
                    PassOutput::Grey10 => Frame {
                        width: cached.width,
                        height: cached.height,
                        rgba: rgba16_to_grey(&cached.rgba, true),
                    },
                    PassOutput::Rgba8 | PassOutput::Rgba16 => cached,
                };
                if let Some(kept) = kept {
                    frames::put(kept, frame.clone());
                }
                out[i] = Some(frame);
                keys.push((kept, on_disk));
                continue;
            }
            keys.push((kept, on_disk));
            missing_idx.push(i);
        }

        if missing_idx.len() >= 2 {
            let missing_drawings: Vec<&Drawing> =
                missing_idx.iter().map(|&i| drawings[i]).collect();
            let missing_outputs: Vec<PassOutput> =
                missing_idx.iter().map(|&i| outputs[i]).collect();
            let gpu_frames = Self::gpu_frame_passes(&missing_drawings, &missing_outputs, at, scale);
            for (slot, drawn) in missing_idx.iter().zip(gpu_frames) {
                if let Some(frame) = drawn {
                    let fmt = outputs[*slot];
                    let (kept, on_disk) = keys[*slot];
                    if let Some(kept) = kept {
                        frames::put(kept, frame.clone());
                    }
                    if matches!(fmt, PassOutput::Rgba8 | PassOutput::Rgba16)
                        && let Some((disk, dkey)) = drawings[*slot].disk.as_ref().zip(on_disk)
                    {
                        disk.put(dkey, fmt == PassOutput::Rgba16, frame.clone());
                    }
                    out[*slot] = Some(frame);
                }
            }
        }

        out.into_iter()
            .enumerate()
            .map(|(i, frame)| match frame {
                Some(frame) => frame,
                None => {
                    let fmt = outputs[i];
                    let frame = match fmt {
                        PassOutput::Rgba8 => drawings[i].draw_frame(at, scale),
                        PassOutput::Rgba16 => drawings[i].draw_frame16(at, scale),
                        PassOutput::Grey16 | PassOutput::Grey10 => {
                            let ten_bit = fmt == PassOutput::Grey10;
                            let clamped = scale.clamp(1.0 / 16.0, 1.0);
                            if let Some(grey) = drawings[i].gpu_frame_grey(at, clamped, ten_bit) {
                                grey
                            } else {
                                let rgba16 = drawings[i].draw_frame16(at, clamped);
                                Frame {
                                    width: rgba16.width,
                                    height: rgba16.height,
                                    rgba: rgba16_to_grey(&rgba16.rgba, ten_bit),
                                }
                            }
                        }
                    };
                    let (kept, on_disk) = keys[i];
                    if let Some(kept) = kept {
                        frames::put(kept, frame.clone());
                    }
                    if matches!(fmt, PassOutput::Rgba8 | PassOutput::Rgba16)
                        && let Some((disk, dkey)) = drawings[i].disk.as_ref().zip(on_disk)
                    {
                        disk.put(dkey, fmt == PassOutput::Rgba16, frame.clone());
                    }
                    frame
                }
            })
            .collect()
    }

    /// See [`Compositor::frame_passes_on_gpu`](crate::Compositor::frame_passes_on_gpu).
    pub(crate) fn frame_passes_on_gpu(
        drawings: &[&Drawing],
        at: Time,
        scale: f64,
    ) -> Vec<Option<Frame>> {
        let outputs = vec![PassOutput::Rgba8; drawings.len()];
        Self::gpu_frame_passes(drawings, &outputs, at, scale)
    }

    /// The frame at `at` as the GPU draws it, or `None` where [`Drawing::frame`] would give it to the
    /// CPU, even partway through.
    pub(crate) fn frame_on_gpu(&self, at: Time, scale: f64) -> Option<Frame> {
        self.gpu_frame(at, scale.clamp(1.0 / 16.0, 1.0))
    }

    pub(super) fn draw_frame16(&self, at: Time, scale: f64) -> Frame {
        let scale = scale.clamp(1.0 / 16.0, 1.0);
        if let Some(frame) = self.gpu_frame16(at, scale) {
            return frame;
        }
        let mut image = self.draw(0, at, scale);
        if self.pass == Pass::Motion {
            whole_or_nothing(&mut image);
        }
        let mut rgba = match &self.hdr {
            Some(output) if self.pass == Pass::Picture => {
                image.to_signal16_over_black(|c| output.signal(c))
            }
            _ => image.to_rgba16_over_black(),
        };
        self.finish_pass_bytes16(&mut rgba);
        let (width, height) = (image.w as u32, image.h as u32);
        spare::keep(image);
        Frame {
            width,
            height,
            rgba,
        }
    }

    /// What effects are told the picture is.
    pub(crate) fn working(&self) -> WorkingSpace {
        match &self.hdr {
            Some(output) if output.pq => WorkingSpace::Rec2100Pq,
            Some(_) => WorkingSpace::Rec2100Hlg,
            None => WorkingSpace::Rec709,
        }
    }

    pub(super) fn draw_frame(&self, at: Time, scale: f64) -> Frame {
        if scale >= 1.0
            && self.hdr.is_none()
            && self.pass == Pass::Picture
            && let Some(frame) = self.plain_frame(at)
        {
            return frame;
        }
        let scale = scale.clamp(1.0 / 16.0, 1.0);
        if let Some(frame) = self.gpu_frame(at, scale) {
            return frame;
        }
        let mut image = self.draw(0, at, scale);
        if self.pass == Pass::Motion {
            whole_or_nothing(&mut image);
        }
        // A pass is numbers, which no display is to be fitted to.
        if let Some(output) = self.hdr.as_ref().filter(|_| self.pass == Pass::Picture) {
            image.px.par_chunks_mut(4).for_each(|pixel| {
                let sdr = output.sdr([pixel[0], pixel[1], pixel[2]]);
                pixel[..3].copy_from_slice(&sdr);
            });
        }
        let mut rgba = image.to_rgba8_over_black();
        self.finish_pass_bytes(&mut rgba);
        let (width, height) = (image.w as u32, image.h as u32);
        spare::keep(image);
        Frame {
            width,
            height,
            rgba,
        }
    }

    /// Compute finished 8-bit pass bytes directly from an unmodified source pass (`Depth` ->
    /// `Relative`, or `Ids` -> `Matte`) in a single parallel pass without an intermediate copy.
    pub(super) fn derived_pass_bytes(&self, src: &[u8]) -> Vec<u8> {
        let mut out = vec![0u8; src.len()];
        if self.pass == Pass::Relative && self.matte.is_empty() {
            let (least, most) = src
                .par_chunks(16_384)
                .map(|chunk| {
                    let (mut lo, mut hi) = (u8::MAX, 0u8);
                    for p in chunk.as_chunks::<4>().0 {
                        if p[0] > 0 {
                            lo = lo.min(p[0]);
                            hi = hi.max(p[0]);
                        }
                    }
                    (lo, hi)
                })
                .reduce(|| (u8::MAX, 0u8), |a, b| (a.0.min(b.0), a.1.max(b.1)));
            if most == 0 {
                out.par_chunks_mut(16_384)
                    .zip(src.par_chunks(16_384))
                    .for_each(|(dst, s)| dst.copy_from_slice(s));
                return out;
            }
            let mut lut = [0u8; 256];
            let span = f64::from(most - least).max(1.0);
            for v in least..=most {
                lut[usize::from(v)] = if most > least {
                    (1.0 + f64::from(v - least) / span * 254.0).round() as u8
                } else {
                    u8::MAX
                };
            }
            out.par_chunks_mut(16_384)
                .zip(src.par_chunks(16_384))
                .for_each(|(dst, s)| {
                    for (dp, sp) in dst
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(s.as_chunks::<4>().0)
                    {
                        let g = lut[usize::from(sp[0])];
                        *dp = if sp[0] > 0 { [g, g, g, sp[3]] } else { *sp };
                    }
                });
            return out;
        }
        if self.pass != Pass::Relative && !self.matte.is_empty() {
            let matte = &self.matte;
            out.par_chunks_mut(16_384)
                .zip(src.par_chunks(16_384))
                .for_each(|(dst, s)| {
                    for (dp, sp) in dst
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(s.as_chunks::<4>().0)
                    {
                        let its = matte.iter().any(|color| {
                            color[0].abs_diff(sp[0]) <= NEAR
                                && color[1].abs_diff(sp[1]) <= NEAR
                                && color[2].abs_diff(sp[2]) <= NEAR
                        });
                        let v = if its { u8::MAX } else { 0 };
                        *dp = [v, v, v, sp[3]];
                    }
                });
            return out;
        }
        out.par_chunks_mut(16_384)
            .zip(src.par_chunks(16_384))
            .for_each(|(dst, s)| dst.copy_from_slice(s));
        self.finish_pass_bytes(&mut out);
        out
    }

    /// 16-bit counterpart of [`Self::derived_pass_bytes`].
    pub(super) fn derived_pass_bytes16(&self, src: &[u8]) -> Vec<u8> {
        let mut out = vec![0u8; src.len()];
        out.par_chunks_mut(32_768)
            .zip(src.par_chunks(32_768))
            .for_each(|(dst, s)| dst.copy_from_slice(s));
        self.finish_pass_bytes16(&mut out);
        out
    }

    /// Finish 8-bit pass bytes after sRGB encoding: relative-depth stretching and matte selection.
    pub(super) fn finish_pass_bytes(&self, rgba: &mut [u8]) {
        if self.pass == Pass::Relative {
            stretch_to_its_own(rgba);
        }
        if !self.matte.is_empty() {
            rgba.par_chunks_mut(4).for_each(|pixel| {
                let its = self.matte.iter().any(|color| {
                    color
                        .iter()
                        .zip(pixel.iter())
                        .all(|(a, b)| a.abs_diff(*b) <= NEAR)
                });
                pixel[..3].fill(if its { u8::MAX } else { 0 });
            });
        }
    }

    /// Finish 16-bit pass bytes after sRGB encoding: relative-depth stretching and matte selection.
    pub(super) fn finish_pass_bytes16(&self, rgba: &mut [u8]) {
        if self.pass == Pass::Relative {
            stretch_to_its_own16(rgba);
        }
        if !self.matte.is_empty() {
            rgba.par_chunks_mut(8).for_each(|pixel| {
                let byte = |at: usize| {
                    let code = u16::from_le_bytes([pixel[at * 2], pixel[at * 2 + 1]]);
                    ((u32::from(code) * 255 + 32_767) / 65_535) as u8
                };
                let its = self
                    .matte
                    .iter()
                    .any(|color| (0..3).all(|at| color[at].abs_diff(byte(at)) <= NEAR));
                pixel[..6].fill(if its { u8::MAX } else { 0 });
            });
        }
    }

    /// See [`Compositor::frame_key`](crate::Compositor::frame_key).
    pub fn frame_key(&self, at: Time, scale: f64) -> Option<u64> {
        let mut hash = DefaultHasher::new();
        scale.clamp(1.0 / 16.0, 1.0).to_bits().hash(&mut hash);
        self.hdr.as_ref().map(|output| output.pq).hash(&mut hash);
        self.captions.hash(&mut hash);
        // Only where it is not the picture, so that a picture's number is what it was.
        if self.pass != Pass::Picture {
            self.pass.hash(&mut hash);
        }
        // A motion pass is of how far things go in a frame, however long that is, by the
        // height of what the file keeps of it.
        if self.pass == Pass::Motion {
            self.step.flicks().hash(&mut hash);
            self.kept.to_bits().hash(&mut hash);
        }
        self.matte.hash(&mut hash);
        // Only where it is, so that a pass drawn soft has the number it had.
        if self.hard {
            self.hard.hash(&mut hash);
        }
        // And so with this. Each clip left out keeps its place among the colors of an ids
        // pass, which the clips drawn do not say: a frame of the same clips with no other
        // in the sequence has other colors.
        if self.only_filmed {
            self.only_filmed.hash(&mut hash);
        }
        self.hash_sequence(&mut hash, 0, at)?;
        Some(hash.finish())
    }

    /// Hash everything sequence `index` at its time `at` draws from.
    pub(super) fn hash_sequence(
        &self,
        hash: &mut DefaultHasher,
        index: usize,
        at: Time,
    ) -> Option<()> {
        self.hash_sequence_of(hash, index, at, None)
    }

    /// [`Drawing::hash_sequence`], of the one track `angle` when it names one.
    pub(super) fn hash_sequence_of(
        &self,
        hash: &mut DefaultHasher,
        index: usize,
        at: Time,
        angle: Option<&Id>,
    ) -> Option<()> {
        let plan = &self.sequences[index];
        (
            plan.width,
            plan.height,
            plan.rate.fps().to_bits(),
            plan.drop_frame,
        )
            .hash(hash);
        if let Some(digest) = plan.physics_digest {
            digest.hash(hash);
            at.flicks().hash(hash);
        }
        for track in plan.tracks.iter().filter(|track| track.drawn(angle)) {
            for (place, shown) in track.shown.iter().enumerate() {
                if !shown.shows(at) {
                    continue;
                }
                self.hash_shown(hash, plan, shown, at)?;
                hash_pairs(hash, track, place, at);
            }
            for dip in track.dips.iter().filter(|dip| dip.shows(at)) {
                (dip.color.r, dip.color.g, dip.color.b, dip.color.a).hash(hash);
                progress(at, dip.from, dip.to).to_bits().hash(hash);
            }
        }
        if self.captions {
            for caption in plan.captions.iter().filter(|caption| caption.shows(at)) {
                caption.text.hash(hash);
            }
        }
        Some(())
    }

    /// Hash everything clip `shown` of sequence `plan` at its time `at` draws from, but for the
    /// transitions that mix it: the clip, its parents, how it enters, and a sequence it nests.
    fn hash_shown(
        &self,
        hash: &mut DefaultHasher,
        plan: &SequencePlan,
        shown: &Shown,
        at: Time,
    ) -> Option<()> {
        let clip = &shown.plan;
        let time = clip.clip.time_at(at);
        clip.digest?.hash(hash);
        time.flicks().hash(hash);
        clip.shown.to_bits().hash(hash);
        clip.letterboxed.hash(hash);
        // All of a parent, its place in depth with the rest, and when in it this is.
        for rig in plan.parents_of(&clip.clip) {
            rig.digest?.hash(hash);
            rig.clip.time_at(at).flicks().hash(hash);
        }
        if clip.reads_sequence_time {
            at.flicks().hash(hash);
        }
        if let Some((reveal, start, end)) = shown.reveal {
            format!("{reveal:?}").hash(hash);
            progress(at, start, end).to_bits().hash(hash);
        }
        if let Source::Nested {
            sequence: nested,
            map,
            angle,
        } = &clip.source
        {
            let inner = &self.sequences[*nested];
            let shown = map.nested(time, inner.rate);
            self.hash_sequence_of(hash, *nested, shown, angle.as_ref())?;
        }
        Some(())
    }

    /// A frame that is one media clip alone, untouched, at full size: its
    /// picture as decoded, which drawing it would give again.
    pub(super) fn plain_frame(&self, at: Time) -> Option<Frame> {
        let plan = &self.sequences[0];
        if self.captions && plan.captions.iter().any(|caption| caption.shows(at)) {
            return None;
        }
        let mut showing = plan
            .tracks
            .iter()
            .filter(|track| track.shows)
            .flat_map(|track| {
                let shown = track.shown.iter().filter(|shown| shown.shows(at)).map(Some);
                let dips = track.dips.iter().filter(|dip| dip.shows(at)).map(|_| None);
                shown.chain(dips)
            });
        let shown = showing.next()??;
        if showing.next().is_some() || !shown.plan.plain {
            return None;
        }
        let Source::Media { picture } = shown.plan.source else {
            return None;
        };
        let rgba = self.pictures.rgba(picture, shown.plan.clip.time_at(at))?;
        Some(Frame {
            width: plan.width,
            height: plan.height,
            rgba,
        })
    }
}

/// Hash the transitions of `track` that mix its clip `place` at `at`, and how far each has got.
fn hash_pairs(hash: &mut DefaultHasher, track: &TrackPlan, place: usize, at: Time) {
    for pair in track.pairs.iter().filter(|pair| {
        pair.start <= at && at < pair.end && (pair.from == place || pair.to == place)
    }) {
        format!("{}{:?}", pair.def.id, pair.params).hash(hash);
        (pair.from == place, pair.from_nothing).hash(hash);
        progress(at, pair.start, pair.end).to_bits().hash(hash);
    }
}

/// A depth pass's greys stretched to the nearest and the farthest it has, as they are
/// written: what is in depth goes from one above black, the farthest, to white, the
/// nearest, and what is not stays black. A frame with one distance alone is white there.
fn stretch_to_its_own(rgba: &mut [u8]) {
    let (least, most) = rgba
        .par_chunks(16_384)
        .map(|chunk| {
            let (mut lo, mut hi) = (u8::MAX, 0u8);
            for pixel in chunk.as_chunks::<4>().0 {
                if pixel[0] > 0 {
                    lo = lo.min(pixel[0]);
                    hi = hi.max(pixel[0]);
                }
            }
            (lo, hi)
        })
        .reduce(|| (u8::MAX, 0u8), |a, b| (a.0.min(b.0), a.1.max(b.1)));
    if most == 0 {
        return;
    }
    let mut lut = [0u8; 256];
    let span = f64::from(most - least).max(1.0);
    for v in least..=most {
        lut[usize::from(v)] = if most > least {
            (1.0 + f64::from(v - least) / span * 254.0).round() as u8
        } else {
            u8::MAX
        };
    }
    rgba.par_chunks_mut(16_384).for_each(|chunk| {
        for pixel in chunk.as_chunks_mut::<4>().0 {
            if pixel[0] > 0 {
                let grey = lut[usize::from(pixel[0])];
                pixel[..3].fill(grey);
            }
        }
    });
}

/// [`stretch_to_its_own`] for 16-bit RGBA, little-endian: the farthest is a 255th of white, a step
/// above black at 8 bits, so that it is not taken for black at any depth the file has.
fn stretch_to_its_own16(rgba: &mut [u8]) {
    let grey = |pixel: &[u8]| u16::from_le_bytes([pixel[0], pixel[1]]);
    let (least, most) = rgba
        .par_chunks(32_768)
        .map(|chunk| {
            let (mut lo, mut hi) = (u16::MAX, 0u16);
            for pixel in chunk.as_chunks::<8>().0 {
                let g = grey(pixel);
                if g > 0 {
                    lo = lo.min(g);
                    hi = hi.max(g);
                }
            }
            (lo, hi)
        })
        .reduce(|| (u16::MAX, 0u16), |a, b| (a.0.min(b.0), a.1.max(b.1)));
    if most == 0 {
        return;
    }
    const FARTHEST: f64 = 65_535.0 / 255.0;
    let span = f64::from(most - least).max(1.0);
    rgba.par_chunks_mut(32_768).for_each(|chunk| {
        for pixel in chunk.as_chunks_mut::<8>().0 {
            let here = grey(pixel);
            if here > 0 {
                let stretched = if most > least {
                    (FARTHEST + f64::from(here - least) / span * (65_535.0 - FARTHEST)).round()
                        as u16
                } else {
                    u16::MAX
                };
                let bytes = stretched.to_le_bytes();
                for channel in 0..3 {
                    pixel[channel * 2..channel * 2 + 2].copy_from_slice(&bytes);
                }
            }
        }
    });
}

/// Stretch a single-channel 16-bit little-endian depth buffer in place to `Pass::Relative` range
/// (and optionally round to 10-bit code values for `PassOutput::Grey10`).
pub(super) fn stretch_grey16_in_place(grey: &mut [u8], ten_bit: bool) {
    let (least, most) = grey
        .par_chunks(16_384)
        .map(|chunk| {
            let (mut lo, mut hi) = (u16::MAX, 0u16);
            for pixel in chunk.as_chunks::<2>().0 {
                let g = u16::from_le_bytes(*pixel);
                if g > 0 {
                    lo = lo.min(g);
                    hi = hi.max(g);
                }
            }
            (lo, hi)
        })
        .reduce(|| (u16::MAX, 0u16), |a, b| (a.0.min(b.0), a.1.max(b.1)));
    if most == 0 {
        return;
    }
    const FARTHEST: f64 = 65_535.0 / 255.0;
    let span = f64::from(most - least).max(1.0);
    grey.par_chunks_mut(16_384).for_each(|chunk| {
        for pixel in chunk.as_chunks_mut::<2>().0 {
            let here = u16::from_le_bytes(*pixel);
            if here > 0 {
                let mut stretched = if most > least {
                    (FARTHEST + f64::from(here - least) / span * (65_535.0 - FARTHEST)).round()
                        as u16
                } else {
                    u16::MAX
                };
                if ten_bit {
                    stretched = ((u32::from(stretched) * 1023 + 32_767) / 65_535) as u16;
                }
                *pixel = stretched.to_le_bytes();
            }
        }
    });
}

/// Derive a 16-bit (or 10-bit rounded) `Pass::Relative` grey buffer directly from a 16-bit
/// `Pass::Depth` grey buffer in one parallel allocation + transform.
pub(super) fn derived_relative_grey16(src_grey16: &[u8], ten_bit: bool) -> Vec<u8> {
    let mut out = vec![0u8; src_grey16.len()];
    let (least, most) = src_grey16
        .par_chunks(16_384)
        .map(|chunk| {
            let (mut lo, mut hi) = (u16::MAX, 0u16);
            for pixel in chunk.as_chunks::<2>().0 {
                let g = u16::from_le_bytes(*pixel);
                if g > 0 {
                    lo = lo.min(g);
                    hi = hi.max(g);
                }
            }
            (lo, hi)
        })
        .reduce(|| (u16::MAX, 0u16), |a, b| (a.0.min(b.0), a.1.max(b.1)));
    if most == 0 {
        return out;
    }
    const FARTHEST: f64 = 65_535.0 / 255.0;
    let span = f64::from(most - least).max(1.0);
    out.par_chunks_mut(16_384)
        .zip(src_grey16.par_chunks(16_384))
        .for_each(|(dst, src)| {
            for (dp, sp) in dst
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<2>().0)
            {
                let here = u16::from_le_bytes(*sp);
                if here > 0 {
                    let mut stretched = if most > least {
                        (FARTHEST + f64::from(here - least) / span * (65_535.0 - FARTHEST)).round()
                            as u16
                    } else {
                        u16::MAX
                    };
                    if ten_bit {
                        stretched = ((u32::from(stretched) * 1023 + 32_767) / 65_535) as u16;
                    }
                    *dp = stretched.to_le_bytes();
                }
            }
        });
    out
}

/// Round a 16-bit single-channel grey buffer to 10-bit code values in place (`PassOutput::Grey10`).
pub(super) fn grey16_to_grey10_in_place(grey: &mut [u8]) {
    grey.par_chunks_mut(16_384).for_each(|chunk| {
        for pixel in chunk.as_chunks_mut::<2>().0 {
            let g = u16::from_le_bytes(*pixel);
            *pixel = (((u32::from(g) * 1023 + 32_767) / 65_535) as u16).to_le_bytes();
        }
    });
}

/// Extract single-channel 16-bit (or 10-bit rounded) grey pixels from 16-bit RGBA bytes in parallel.
pub(super) fn rgba16_to_grey(rgba16: &[u8], ten_bit: bool) -> Vec<u8> {
    let pixels = rgba16.len() / 8;
    let mut out = vec![0u8; pixels * 2];
    out.par_chunks_mut(8_192)
        .zip(rgba16.par_chunks(32_768))
        .for_each(|(dst, src)| {
            for (dp, sp) in dst
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<8>().0)
            {
                let g = u16::from_le_bytes([sp[0], sp[1]]);
                let g = if ten_bit {
                    ((u32::from(g) * 1023 + 32_767) / 65_535) as u16
                } else {
                    g
                };
                *dp = g.to_le_bytes();
            }
        });
    out
}
