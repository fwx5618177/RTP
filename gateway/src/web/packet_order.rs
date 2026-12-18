// Shared with the optional gateway-profile load receiver. Both operate on
// one Opus or PCMU packet per 20 ms. The normal load control uses defaults.
use std::time::Duration;
use str0m::RtcConfig;

pub(super) fn bounded(config: RtcConfig) -> RtcConfig {
    // Give a missing packet one following frame to arrive, then let
    // playout handle the loss. Release a final frame even before DTX.
    config
        .set_reordering_size_audio(2)
        .set_reordering_timeout_audio(Some(Duration::from_millis(40)))
}
