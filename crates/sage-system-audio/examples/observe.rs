//! Read-only hardware probe; never sets a property or starts an audio stream.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let start = std::time::Instant::now();
    let state = sage_system_audio::CoreAudio.snapshot()?;
    println!(
        "device_id={} volume_controls={} mute_controls={} snapshot_us={} writes=0",
        state.device_id,
        state.volumes.len(),
        state.mutes.len(),
        start.elapsed().as_micros()
    );
    for control in state.volumes {
        println!(
            "volume channel={} scalar={}",
            control.channel, control.value
        );
    }
    for control in state.mutes {
        println!("mute channel={} value={}", control.channel, control.value);
    }
    Ok(())
}
