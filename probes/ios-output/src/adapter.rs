//! Private output-only host experiment. No device or engine binding.
#[derive(Debug, PartialEq)]
pub(crate) enum Error {
    Format,
    Capacity,
    Length,
    Position,
}

pub(crate) struct Adapter<S> {
    rate: u32,
    position: u64,
    scratch: S,
    pub(crate) samples: usize,
}

impl<S: AsMut<[f32]>> Adapter<S> {
    /// Supply actual granted values and reusable interleaved stereo storage.
    pub(crate) fn open(
        rate: u32,
        channels: u16,
        max_frames: u32,
        mut scratch: S,
    ) -> Result<Self, Error> {
        if rate < 8000 || channels != 2 {
            return Err(Error::Format);
        }
        let frames = (scratch.as_mut().len() / 2).min(max_frames as usize);
        if frames == 0 {
            return Err(Error::Capacity);
        }
        Ok(Self {
            rate,
            position: 0,
            scratch,
            samples: frames * 2,
        })
    }

    /// The processor receives granted Hz, absolute stream frame and exactly
    /// two samples per frame. It may leave a silent suffix unwritten.
    pub(crate) fn render(
        &mut self,
        frames: usize,
        output: &mut [f32],
        mut process: impl FnMut(u32, u64, &mut [f32]),
    ) -> Result<(), Error> {
        if frames.checked_mul(2) != Some(output.len()) {
            output.fill(0.);
            return Err(Error::Length);
        }
        if self.position.checked_add(frames as u64).is_none() {
            output.fill(0.);
            return Err(Error::Position);
        }
        for dest in output.chunks_mut(self.samples) {
            let block = &mut self.scratch.as_mut()[..dest.len()];
            block.fill(0.);
            process(self.rate, self.position, block);
            dest.copy_from_slice(block);
            self.position += (block.len() / 2) as u64;
        }
        Ok(())
    }
}

#[test]
fn invalid_grants() {
    for (rate, ch, max, len, err) in [
        (7999, 2, 4, 8, Error::Format),
        (48000, 1, 4, 8, Error::Format),
        (48000, 6, 4, 8, Error::Format),
        (48000, 2, 0, 8, Error::Capacity),
        (48000, 2, 4, 1, Error::Capacity),
    ] {
        assert_eq!(
            Adapter::open(rate, ch, max, &mut [0.; 8][..len]).err(),
            Some(err)
        );
    }
}

#[test]
fn lower_of_grant_and_storage() {
    for (max, len) in [(3, 16), (16, 7)] {
        let mut buf = [0.; 16];
        let mut host = Adapter::open(8000, 2, max, &mut buf[..len]).unwrap();
        let mut calls = vec![];
        host.render(10, &mut [0.; 20], |_, pos, block| {
            calls.push((pos, block.len() / 2))
        })
        .unwrap();
        assert_eq!(calls, [(0, 3), (3, 3), (6, 3), (9, 1)]);
    }
}

#[cfg(test)]
fn markers(_: u32, pos: u64, block: &mut [f32]) {
    for (i, pair) in block.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let n = (pos + i as u64 + 1) as f32;
        pair.copy_from_slice(&[n, -n]);
    }
}

#[test]
fn stereo_boundary() {
    for frames in [0, 512, 513] {
        let mut scratch = [99.; 1024];
        let mut host = Adapter::open(48000, 2, 512, &mut scratch).unwrap();
        let mut output = vec![f32::NAN; frames * 2];
        let mut sizes = vec![];
        host.render(frames, &mut output, |hz, pos, b| {
            sizes.push(b.len() / 2);
            markers(hz, pos, b);
        })
        .unwrap();
        assert_eq!(
            sizes,
            match frames {
                0 => vec![],
                512 => vec![512],
                _ => vec![512, 1],
            }
        );
        for (i, pair) in output.as_chunks::<2>().0.iter().enumerate() {
            let n = i as f32 + 1.;
            assert_eq!(*pair, [n, -n]);
        }
    }
}

#[test]
fn silent_suffix_after_short_source() {
    let mut scratch = [99.; 8];
    let mut host = Adapter::open(48000, 2, 4, &mut scratch).unwrap();
    let mut output = [99.; 14];
    host.render(7, &mut output, |_, pos, b| {
        let count = b.len().min(2 * (5 - pos as usize));
        b[..count].fill(1.);
    })
    .unwrap();
    assert_eq!(output[..10], [1.; 10]);
    assert_eq!(output[10..], [0.; 4]);
}

#[test]
fn malformed_output_and_wrap_fail_before_processing() {
    let mut scratch = [0.; 4];
    let mut host = Adapter::open(48000, 2, 2, &mut scratch).unwrap();
    for (pos, n, err) in [
        (0, 1, Error::Length),
        (0, usize::MAX / 2 + 3, Error::Length),
        (u64::MAX - 1, 2, Error::Position),
    ] {
        host.position = pos;
        let mut output = [1.; 4];
        assert_eq!(host.render(n, &mut output, |_, _, _| panic!()), Err(err));
        assert_eq!(output, [0.; 4]);
        assert_eq!(host.position, pos);
    }
}

#[test]
fn irregular_partitions_match_absolute_frames() {
    let mut scratch = [0.; 1024];
    let mut host = Adapter::open(48000, 2, 512, &mut scratch).unwrap();
    let mut pcm = vec![0.; 192000];
    let mut offset = 0;
    for frames in [317, 511, 1024, 128, 7]
        .into_iter()
        .cycle()
        .take(48 * 5)
        .chain([624])
    {
        let end = offset + frames * 2;
        host.render(frames, &mut pcm[offset..end], markers).unwrap();
        offset = end;
    }
    assert_eq!(host.position, 96000);
    for (i, pair) in pcm.as_chunks::<2>().0.iter().enumerate() {
        let n = i as f32 + 1.;
        assert_eq!(*pair, [n, -n]);
    }
}

#[test]
fn reopen_uses_new_grant_and_origin() {
    let mut scratch = [0.; 128];
    let requested = 48000;
    for granted in [requested, 44100] {
        let mut host = Adapter::open(granted, 2, 64, &mut scratch).unwrap();
        let mut observed = vec![];
        host.render(65, &mut [0.; 130], |hz, pos, _| observed.push((hz, pos)))
            .unwrap();
        assert_eq!(observed, [(granted, 0), (granted, 64)]);
    }
}

#[cfg(test)]
mod audit {
    use super::*;
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;
    thread_local! { static EVENTS:Cell<usize>=const {Cell::new(0)}; }
    struct Counter;
    #[global_allocator]
    static ALLOCATOR: Counter = Counter;

    // SAFETY: pass the unchanged layout and pointer to System. The counter
    // uses constant-initialized, drop-free TLS with no logging or allocation.
    unsafe impl GlobalAlloc for Counter {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            EVENTS.with(|n| n.set(n.get().wrapping_add(1)));
            unsafe { System.alloc(layout) }
        }
        unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
            EVENTS.with(|n| n.set(n.get().wrapping_add(1)));
            unsafe { System.dealloc(p, layout) }
        }
    }
    #[test]
    fn generated_render_does_no_heap_work() {
        let before = EVENTS.with(Cell::get);
        drop(std::hint::black_box(Box::new(1u32)));
        assert_ne!(EVENTS.with(Cell::get), before);
        let mut scratch = [0.; 1024];
        let mut output = [0.; 1026];
        let mut host = Adapter::open(48000, 2, 512, &mut scratch).unwrap();
        let before = EVENTS.with(Cell::get);
        for _ in 0..100 {
            host.render(513, &mut output, markers).unwrap();
            std::hint::black_box(&output);
        }
        assert_eq!(EVENTS.with(Cell::get), before);
    }
}
