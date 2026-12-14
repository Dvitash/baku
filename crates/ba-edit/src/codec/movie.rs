//! Standalone MP4s are packet remuxes. No frame duration is derived from a
//! rounded segment duration. Video advances by q on a p-Hz clock; movie and
//! AAC edit list count samples on one 48 kHz clock.
use super::*;
use std::path::Path;

struct Writer(&'static Av, *mut Format);
impl Drop for Writer {
    fn drop(&mut self) {
        // SAFETY: owns the allocated format and its (possibly unopened) IO.
        unsafe {
            let io = &mut (*self.1).io;
            if !io.is_null() {
                (self.0.avio_closep)(io);
            }
            (self.0.avformat_free_context)(self.1)
        }
    }
}

impl Writer {
    fn add(&mut self, kind: Kind, data: &Packets) -> Result<()> {
        let av = self.0;
        ensure!(
            !data.header.is_empty() && data.header.len() <= 1 << 20,
            "invalid codec header"
        );
        // SAFETY: avformat_new_stream attaches a fresh, owned stream to the
        // format. extradata requires AV_INPUT_BUFFER_PADDING_SIZE zero bytes
        // and is freed with the parameters by avformat_free_context.
        unsafe {
            let s = (av.avformat_new_stream)(self.1, null())
                .as_mut()
                .context("new stream")?;
            let p = s.params.as_mut().context("new stream parameters")?;
            kind.configure(av, p)?;
            s.clock = match kind {
                Kind::Picture(_) => {
                    s.fps = p.rate;
                    [1, p.rate[0]]
                }
                Kind::Sound => [1, HZ],
            };
            p.priming = data.priming;
            p.extra_len = data.header.len() as i32;
            p.extra = (av.av_mallocz)(data.header.len() + 64).cast();
            ensure!(!p.extra.is_null(), "codec header allocation");
            ptr::copy_nonoverlapping(data.header.as_ptr(), p.extra, data.header.len());
        }
        Ok(())
    }

    fn write(
        &self,
        packet: &mut Owned<Packet>,
        stream: i32,
        bytes: &[u8],
        pts: i64,
        duration: i64,
        key: bool,
    ) -> Result<()> {
        let av = self.0;
        ensure!(!bytes.is_empty() && duration > 0, "empty or untimed packet");
        // SAFETY: av_new_packet allocates the payload, then the muxer takes
        // ownership (including on error), blanking the reusable packet.
        unsafe {
            av.check((av.av_new_packet)(packet.0, bytes.len().try_into()?))?;
            let p = &mut *packet.0;
            ptr::copy_nonoverlapping(bytes.as_ptr(), p.data, bytes.len());
            p.stream = stream;
            p.pts = pts;
            p.dts = pts;
            p.duration = duration;
            p.flags = i32::from(key);
            av.check((av.av_interleaved_write_frame)(self.1, packet.0))
        }
    }
}

fn filename(path: &Path) -> Result<CString> {
    ensure!(path.is_absolute(), "movie path must be absolute");
    Ok(CString::new(
        path.to_str().context("non-UTF-8 media path")?,
    )?)
}

pub fn mux(
    path: &Path,
    v: Video,
    segments: &[Packets],
    audio: &Packets,
    samples: i64,
) -> Result<()> {
    let av = sys::get()?;
    let path = filename(path)?;
    let first = segments.first().context("empty picture playlist")?;
    let mut frames = 0i64;
    for seg in segments {
        ensure!(
            seg.header == first.header
                && (1..=48).contains(&seg.units.len())
                && idr(&seg.units[0], v.hdr),
            "incompatible video headers or open GOP"
        );
        frames += seg.units.len() as i64;
    }
    ensure!(
        v.rate.sample(frames)? == samples
            && samples > 0
            && audio.priming > 0
            && audio.units.len() as i64 == (samples + i64::from(audio.priming) + AU - 1) / AU,
        "incompatible audio print"
    );
    let mut fmt = null_mut();
    // SAFETY: literal format, absolute filesystem path and out-pointer live for the call.
    av.check(unsafe {
        (av.avformat_alloc_output_context2)(&mut fmt, null_mut(), c"mp4".as_ptr(), path.as_ptr())
    })?;
    ensure!(!fmt.is_null(), "MP4 muxer unavailable");
    let mut writer = Writer(av, fmt);
    writer.add(Kind::Picture(v), first)?;
    writer.add(Kind::Sound, audio)?;
    let mut opts = Options::new(av);
    opts.set(c"movie_timescale", "48000")?;
    opts.set(c"video_track_timescale", &v.rate.num.to_string())?;
    opts.set(c"movflags", "+faststart")?;
    opts.set(c"use_editlist", "1")?;
    // SAFETY: writer owns fmt; the two freshly added streams live until drop.
    unsafe {
        av.check((av.avio_open)(&mut (*fmt).io, path.as_ptr(), 2))?;
        av.check((av.avformat_write_header)(fmt, &mut opts.1))?;
        opts.consumed()?;
        for (i, ts) in [v.rate.num as i32, HZ].into_iter().enumerate() {
            ensure!(
                (**(*fmt).streams.add(i)).clock == [1, ts],
                "MP4 changed track clock"
            );
        }
    }
    // SAFETY: owned packet allocation is paired with av_packet_free.
    let mut pkt = unsafe { Owned::new((av.av_packet_alloc)(), av.av_packet_free)? };
    let mut music = audio.units.iter();
    let mut a = -i64::from(audio.priming);
    let mut video = 0;
    let mut write_audio = |pkt: &mut Owned<Packet>, until: i64| -> Result<()> {
        while a < samples && a * i64::from(v.rate.num) <= until {
            let duration = AU.min(samples - a);
            writer.write(
                pkt,
                1,
                music.next().context("missing audio unit")?,
                a,
                duration,
                true,
            )?;
            a += duration;
        }
        Ok(())
    };
    for seg in segments {
        for (i, unit) in seg.units.iter().enumerate() {
            write_audio(&mut pkt, video * i64::from(HZ))?;
            writer.write(&mut pkt, 0, unit, video, i64::from(v.rate.den), i == 0)?;
            video += i64::from(v.rate.den);
        }
    }
    write_audio(&mut pkt, i64::MAX)?;
    // SAFETY: header written, all packets submitted. Check trailer *and* IO flush.
    unsafe {
        av.check((av.av_write_trailer)(fmt))?;
        av.check((av.avio_closep)(&mut (*fmt).io))
    }
}

struct Decoder {
    av: &'static Av,
    ctx: Owned<std::ffi::c_void>,
    frame: Owned<Frame>,
}
impl Decoder {
    fn new(av: &'static Av, stream: &Stream, kind: Kind) -> Result<Self> {
        // SAFETY: the caller keeps the format alive throughout stream setup.
        // Parameters are copied by the SDK into the owned decoder context.
        unsafe {
            let p = stream
                .params
                .as_ref()
                .context("missing decoder parameters")?;
            let codec = kind.encoder(av)?;
            ensure!(p.kind == codec.kind && p.id == codec.id, "unexpected codec");
            match kind {
                Kind::Picture(v) => {
                    let tags = if v.hdr { [9, 16, 9] } else { [1, 1, 1] };
                    ensure!(
                        [p.w as u32, p.h as u32] == v.size
                            && p.format == kind.format(av)
                            && [p.primaries, p.transfer, p.space] == tags
                            && p.range == 1
                            && stream.clock == [1, v.rate.num as i32],
                        "wrong video signal, dimensions or clock"
                    );
                }
                Kind::Sound => ensure!(
                    p.sample_rate == HZ && p.layout.channels == 2 && stream.clock == [1, HZ],
                    "wrong audio format"
                ),
            }
            let codec = (av.avcodec_find_decoder)(p.id);
            ensure!(!codec.is_null(), "missing decoder");
            let ctx = Owned::new((av.avcodec_alloc_context3)(codec), av.avcodec_free_context)?;
            av.check((av.avcodec_parameters_to_context)(ctx.0, p))?;
            av.check((av.av_opt_set)(
                ctx.0,
                c"threads".as_ptr(),
                c"2".as_ptr(),
                0,
            ))?;
            av.check((av.av_opt_set)(
                ctx.0,
                c"err_detect".as_ptr(),
                c"explode".as_ptr(),
                0,
            ))?;
            av.check((av.avcodec_open2)(ctx.0, codec, null_mut()))?;
            Ok(Self {
                av,
                ctx,
                frame: Owned::new((av.av_frame_alloc)(), av.av_frame_free)?,
            })
        }
    }

    fn push(
        &mut self,
        pkt: *const Packet,
        mut read: impl FnMut(&Frame) -> Result<()>,
    ) -> Result<()> {
        let av = self.av;
        // SAFETY: the demux packet remains live until send returns. A null
        // packet flushes the decoder. Each borrowed frame expires before unref.
        unsafe {
            av.check((av.avcodec_send_packet)(self.ctx.0, pkt))?;
            loop {
                let rc = (av.avcodec_receive_frame)(self.ctx.0, self.frame.0);
                if rc == EOF || (!pkt.is_null() && rc == AGAIN) {
                    break;
                }
                av.check(rc)?;
                let f = &*self.frame.0;
                ensure!(
                    f.flags & 1 == 0 && f.decode_errors == 0,
                    "corrupt decoded frame at {}",
                    f.pts
                );
                read(f)?;
                (av.av_frame_unref)(self.frame.0);
            }
        }
        Ok(())
    }
}

fn yuv(frame: &Frame, v: Video) -> Result<[Vec<u8>; 3]> {
    let mut result: [Vec<u8>; 3] = Default::default();
    for (i, plane) in result.iter_mut().enumerate() {
        let subsample = usize::from(i > 0);
        let width = (v.size[0] as usize >> subsample) << usize::from(v.hdr);
        let height = v.size[1] as usize >> subsample;
        let stride = usize::try_from(frame.stride[i])?;
        ensure!(
            stride >= width && !frame.data[i].is_null(),
            "unexpected decoder plane"
        );
        plane.reserve_exact(width * height);
        for row in 0..height {
            // SAFETY: exact decoded format/shape checked before entry. Ignore
            // padding; each row is valid for at least width bytes.
            plane.extend_from_slice(unsafe {
                slice::from_raw_parts(frame.data[i].add(stride * row), width)
            });
        }
    }
    Ok(result)
}

/// Full presentation check, including delayed decoder output. `read` gets
/// packed YUV planes only for the lifetime of one video frame. Audio decoder
/// padding is allowed only beyond the independently verified AAC edit.
pub fn decode(
    path: &Path,
    v: Video,
    frames: u32,
    samples: usize,
    mut read: impl FnMut(u32, [&[u8]; 3]) -> Result<()>,
) -> Result<Vec<f32>> {
    let av = sys::get()?;
    let path = filename(path)?;
    let mut opts = Options::new(av);
    opts.set(c"protocol_whitelist", "file")?;
    opts.set(c"format_whitelist", "mov,mp4,m4a,3gp,3g2,mj2")?;
    let mut fmt = null_mut();
    // SAFETY: local absolute file, no protocols/playlist expansion. Input
    // context and packet outlive all dependent stream and frame borrows.
    let (_input, pkt, mut decoders) = unsafe {
        av.check((av.avformat_open_input)(
            &mut fmt,
            path.as_ptr(),
            null_mut(),
            &mut opts.1,
        ))?;
        let input = Owned::new(fmt, av.avformat_close_input)?;
        av.check((av.avformat_find_stream_info)(fmt, null_mut()))?;
        ensure!((*fmt).count == 2, "expected one video, one audio stream");
        let streams = (*fmt).streams;
        let video = Decoder::new(av, &**streams, Kind::Picture(v))?;
        let sound = Decoder::new(av, &**streams.add(1), Kind::Sound)?;
        (
            input,
            Owned::new((av.av_packet_alloc)(), av.av_packet_free)?,
            [video, sound],
        )
    };
    let mut index = 0;
    let mut audio = Vec::new();
    let mut feed = |i: usize, packet: *const Packet| {
        decoders[i].push(packet, |frame| {
            if i == 0 {
                ensure!(
                    index < frames
                        && frame.pts == i64::from(index) * i64::from(v.rate.den)
                        && [frame.w as u32, frame.h as u32] == v.size
                        && frame.format == Kind::Picture(v).format(av),
                    "invalid video frame {index} or PTS {}",
                    frame.pts
                );
                let planes = yuv(frame, v)?;
                read(index, planes.each_ref().map(Vec::as_slice))?;
                index += 1;
            } else {
                ensure!(
                    frame.format == FLTP
                        && frame.sample_rate == HZ
                        && frame.layout.channels == 2
                        && (1..=AU as i32).contains(&frame.samples)
                        && frame.stride[0] >= frame.samples * 4
                        && frame.pts == audio.len() as i64 / 2
                        && audio.len() / 2 < samples,
                    "invalid AAC frame or PTS {}",
                    frame.pts
                );
                let len = frame.samples as usize;
                ensure!(
                    !frame.data[0].is_null() && !frame.data[1].is_null(),
                    "missing AAC plane"
                );
                // SAFETY: verified stereo FLTP from AAC within this decoder callback.
                let [l, r] = [0, 1]
                    .map(|c| unsafe { slice::from_raw_parts(frame.data[c].cast::<f32>(), len) });
                audio.extend(l.iter().zip(r).flat_map(|(&l, &r)| [l, r]));
            }
            Ok(())
        })
    };
    loop {
        // SAFETY: the demuxer fills our reusable packet. Feed both decoders in
        // order, releasing the demuxer's reference after every successful read.
        unsafe {
            let rc = (av.av_read_frame)(fmt, pkt.0);
            if rc == EOF {
                break;
            }
            av.check(rc)?;
            let p = &*pkt.0;
            ensure!(
                (0..2).contains(&p.stream) && p.flags & 2 == 0 && p.dts == p.pts && p.size > 0,
                "corrupt or reordered packet"
            );
            feed(p.stream as usize, pkt.0)?;
            (av.av_packet_unref)(pkt.0);
        }
    }
    feed(0, null())?;
    feed(1, null())?;
    ensure!(
        index == frames && (samples..samples + AU as usize).contains(&(audio.len() / 2)),
        "truncated or extra media: {index}/{frames} frames, {}/{samples} samples",
        audio.len() / 2
    );
    audio.truncate(samples * 2);
    Ok(audio)
}
