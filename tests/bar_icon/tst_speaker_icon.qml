import QtQuick
import QtTest
import "../../"

// QT_QPA_PLATFORM=offscreen qmltestrunner -input plugins/oureq/tests/bar_icon
TestCase {
  name: "SpeakerIcon"
  when: windowShown

  Component {
    id: icon
    SpeakerIcon { duration: 0 }
  }

  function test_waves_follow_the_level_by_thirds_data() {
    return [
      { tag: "silent", level: 0, waves: 0 },
      { tag: "1%", level: 0.01, waves: 1 },
      { tag: "33%", level: 0.33, waves: 1 },
      { tag: "34%", level: 0.34, waves: 2 },
      { tag: "66%", level: 0.66, waves: 2 },
      { tag: "67%", level: 0.67, waves: 3 },
      { tag: "100%", level: 1, waves: 3 },
      { tag: "boosted", level: 1.5, waves: 3 },
    ]
  }

  function test_waves_follow_the_level_by_thirds(data) {
    const speaker = createTemporaryObject(icon, this, { level: data.level })
    compare(speaker.waves, data.waves)
    const lit = [speaker.wave1, speaker.wave2, speaker.wave3].filter(value => value === 1).length
    compare(lit, data.waves)
    compare(speaker.cross, 0)
  }

  function test_muted_shows_the_cross_and_no_waves() {
    const speaker = createTemporaryObject(icon, this, { level: 0.8, muted: true })
    compare(speaker.waves, 0)
    compare([speaker.wave1, speaker.wave2, speaker.wave3], [0, 0, 0])
    compare(speaker.cross, 1)
  }

  // The bar scales the icon by its bounds: a quiet speaker must not grow.
  function test_every_level_keeps_one_size() {
    const quiet = createTemporaryObject(icon, this, { level: 0.05 })
    const loud = createTemporaryObject(icon, this, { level: 1 })
    const muted = createTemporaryObject(icon, this, { muted: true })
    tryVerify(() => quiet.boundingRect.width > 0 && loud.boundingRect.width > 0 && muted.boundingRect.width > 0)
    compare(quiet.boundingRect, loud.boundingRect)
    compare(muted.boundingRect, loud.boundingRect)
  }
}
