use bribey_providers::asr;

/// 16 kHz mono f32 from an ffmpeg lavfi source.
fn audio(source: &str) -> Vec<f32> {
    let out = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-f", "lavfi", "-i", source, "-ac", "1", "-ar", "16000", "-f", "f32le", "-"])
        .output()
        .expect("ffmpeg");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    out.stdout.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect()
}

#[test]
fn transcribes_silence_and_speech_in_one_process() {
    if !asr::available() || asr::model_files().is_none() {
        eprintln!("skipped: no speech runtime or model files");
        return;
    }
    assert_eq!(asr::transcribe(&[]).unwrap(), "");
    assert_eq!(asr::transcribe(&[0.0]).unwrap(), ""); // aborted the process before padding
    let silence = asr::transcribe(&audio("anullsrc=r=16000:d=2")).unwrap();
    println!("silence: {silence:?}");
    assert!(silence.len() < 20, "silence gave {silence:?}");

    // Real speech (ffmpeg's flite voice), so a function that always returns "" cannot pass.
    for _ in 0..2 {
        let said = asr::transcribe(&audio("flite=text='hello world this is a test'")).unwrap();
        println!("speech: {said:?}");
        let said = said.to_lowercase();
        assert!(said.contains("hello") && said.contains("test"), "{said:?}");
    }
}
