// The browser runs this factory on the audio rendering thread. Track quiet
// render quanta independently of polling, ICE counters and wall-clock stalls.
export function meter(Processor, rate) {
  return class extends Processor {
    constructor() {
      super();
      this.active = false;
      this.port.onmessage = ({ data }) => {
        this.active = data === "start";
        if (this.active) this.samples = this.quiet = this.longest = 0;
        this.port.postMessage({
          samples: this.samples,
          maxSilenceMs: (1000 * this.longest) / rate,
        });
      };
    }
    process(inputs, outputs) {
      // Permanent silent output keeps the graph scheduled without feeding
      // the received test tones to the machine's speakers.
      if (!this.active) return true;
      const n = outputs[0][0].length;
      this.samples += n;
      let power = 0;
      for (const channel of inputs[0]) {
        for (let i = 0; i < channel.length; i++) power += channel[i] * channel[i];
      }
      // RMS below -50 dBFS, including quanta with no active input.
      this.quiet = power < 1e-5 * n * Math.max(1, inputs[0].length) ? this.quiet + n : 0;
      this.longest = Math.max(this.longest, this.quiet);
      return true;
    }
  };
}
export const source =
  "registerProcessor('silence',(" + meter.toString() + ")(AudioWorkletProcessor,sampleRate))";
