#[cfg(any(all(target_os = "android", feature = "native-aaudio"), test))]
mod callback_slot;

#[cfg(all(target_os = "android", feature = "native-aaudio"))]
mod android;
#[cfg(all(target_os = "android", feature = "native-aaudio"))]
pub(super) use android::open;

#[cfg(not(all(target_os = "android", feature = "native-aaudio")))]
pub(super) fn open(
    _config: super::AndroidAudioConfig,
    _request: &aethergate::OpenRequest,
    _process: Box<dyn aethergate::Process>,
) -> Result<aethergate::Stream, aethergate::OpenError> {
    Err(aethergate::OpenError::Unsupported {
        what: "AAudio is only available on Android".into(),
    })
}
