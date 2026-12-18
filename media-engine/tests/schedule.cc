#include "schedule.hpp"

#include <algorithm>
#include <iostream>
#include <vector>

int main() {
    using namespace service::schedule;
    using namespace std::chrono_literals;
    const std::chrono::steady_clock::time_point start{};
    Timing timing;
    timing.record(start, start + 27ms, start + 28ms);
    timing.record(start + 30ms, start + 31ms, start + 51ms);
    timing.record(start + 52ms, start + 52ms, start + 53ms);
    if (timing.count != 3 || timing.late.peak != 27ms || timing.late.at != start + 27ms ||
        timing.work.peak != 20ms || timing.work.at != start + 51ms ||
        timing.late.overruns != 1 || timing.work.overruns != 1)
        return 1;
    // Independent clients on one worker must never share the previous
    // completion timestamp. A blocked partial write is still one mix.
    MixClock a, b;
    a.begin(timing, start + 1ms);
    a.finish(start + 2ms);
    b.begin(timing, start + 9ms);
    b.finish(start + 10ms);
    a.begin(timing, start + 21ms);
    a.finish(start + 49ms);
    b.begin(timing, start + 50ms);
    b.abandon(start + 150ms);
    if (timing.mixes != 3 || timing.abandoned != 1 ||
        timing.gap.peak != 47ms || timing.gap.at != start + 49ms ||
        timing.delivery.peak != 28ms || timing.delivery.overruns != 1 ||
        timing.incomplete.peak != 100ms || a.pending() || b.pending())
        return 1;
    for (unsigned threads : {1, 2, 3, 4, 7, 8}) {
        for (unsigned rooms : {256, 1024, 4096}) {
            for (unsigned stride : {1, 2, 4, 8}) {
                std::vector<unsigned> load(threads * batches);
                for (unsigned i = 0; i < rooms; ++i) {
                    auto room = static_cast<std::uint16_t>(1 + stride * i);
                    auto owner = worker(room, threads);
                    auto tick = slot(room);
                    if (owner >= threads || tick >= batches)
                        return 1;
                    ++load[owner * batches + tick];
                }
                // Do not burst more than one millisecond of the worker's
                // expected frames at once. Small groups need rounding room.
                auto peak = *std::max_element(load.begin(), load.end());
                auto bound = (rooms + threads * 20 - 1) / (threads * 20) + 3;
                if (peak > bound) {
                    std::cerr << rooms << " rooms, stride " << stride << ", " << threads
                              << " workers: peak " << peak << " exceeds " << bound << '\n';
                    return 1;
                }
            }
        }
    }
}
