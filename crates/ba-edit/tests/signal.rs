//! Measurements at the edges of a finite presentation and a moving source.
use anyhow::Result;
use ba_edit::{
    meter,
    mix::{self, Doppler, Duck, MixState, Role, Stem},
};
use std::collections::BTreeMap;

#[test]
fn true_peak_includes_the_last_intersample_crest() -> Result<()> {
    let mut pcm = vec![0.0; 48000 * 2];
    for (pair, sample) in pcm[47996 * 2..]
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip([-0.8, 0.8, 0.8, -0.8])
    {
        pair.fill(sample);
    }
    let m = meter::measure(&pcm)?;
    pcm.extend([0.; 64]);
    let padded = meter::measure(&pcm)?;
    assert_eq!(m.frames, 48_000);
    assert_eq!(m.peak_sample, 47_996);
    assert!(m.true_peak_dbtp.unwrap() > 2.0, "lost end crest: {m:?}");
    assert_eq!(m.true_peak_dbtp, padded.true_peak_dbtp);
    Ok(())
}

#[test]
fn doppler_dialogue_keys_the_bed_at_arrival_time() -> Result<()> {
    let voice = Stem {
        id: "voice".into(),
        samples: 48000,
        doppler: Some(Doppler {
            apex: 24000,
            speed: 34.3,
            closest: 1.,
            sound_speed: 343.,
        }),
        ..Default::default()
    };
    let bed = Stem {
        id: "bed".into(),
        role: Role::Music,
        samples: 48000,
        duck: Some(Duck {
            key: voice.id.clone(),
            attack: 0,
            release: 0,
            threshold_db: -30.,
            depth_db: 6.,
        }),
        ..Default::default()
    };
    let source = (0..48000)
        .flat_map(|i| [if (6000..6480).contains(&i) { 0.5 } else { 0.0 }, 0.])
        .collect();
    let media = BTreeMap::from([
        (voice.id.clone(), source),
        (bed.id.clone(), [0.0, 0.5].repeat(48000)),
    ]);
    let block = mix::mix_block(&[voice, bed], &media, 0, 48000, &mut MixState::default())?;
    assert_eq!(block.pcm[2 * 6100], 0.);
    assert!(block.pcm[2 * 7800] > 0.49);
    let down = 0.5 * 10f32.powf(-6. / 20.);
    for (i, &[spoken, music]) in block.pcm.as_chunks::<2>().0.iter().enumerate() {
        let expected = if spoken > 10f32.powf(-30. / 20.) {
            down
        } else {
            0.5
        };
        assert!(
            (music - expected).abs() < 1e-6,
            "misaligned at sample {i}: voice {spoken}, bed {music}"
        );
    }
    Ok(())
}

#[test]
fn short_equal_length_signals_test_competing_signed_lags() -> Result<()> {
    let pulse = |center: f32| -> Vec<f32> {
        (0..2000)
            .flat_map(|i| [0.1 * (-((i as f32 - center) / 45.).powi(2)).exp(); 2])
            .collect()
    };
    for delay in [4, -4, 0] {
        let result = meter::alignment(&pulse(973.), &pulse(973. + delay as f32))?;
        assert_eq!(result[0].lag_samples, Some(delay), "{result:?}");
    }
    Ok(())
}
