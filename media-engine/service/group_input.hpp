#pragma once

#include "protocol.hpp"
#include <vector>

namespace service {
// Read the PCM and its trailing probe together. Keep prefetched records in
// the client's handshake buffer, bounded by one maximum record + one probe.
class GroupInput {
    std::size_t first_ = 0, end_ = 0;

public:
    template<class Stream, class Members, class Room>
    bool receive(std::vector<std::uint8_t>& storage, Stream& stream, Members& members, Room& room) {
        unsigned frames = 0, controls = 0, reads = 0;
        for (;;) {
            const auto available = end_ - first_;
            if (available) {
                const auto header = storage[first_];
                const auto size = header ? members.record_size(header) : wire::control_size;
                if (!size) return false;
                // Process probes even after two catch-up frames. Leave a
                // third audio record, including its header, for the next tick.
                if (header ? frames == 2 : controls == audio::max_members) return true;
                if (available >= size) {
                    auto row = std::span(storage).subspan(first_, size);
                    if (header) {
                        if (!members.ingest(row, true)) return false;
                        ++frames;
                    } else {
                        if (!members.control(room, row)) return false;
                        ++controls;
                    }
                    first_ += size;
                    continue;
                }
                if (storage.size() < size + wire::control_size)
                    storage.resize(size + wire::control_size);
            }
            if (++reads > 2 * audio::max_members + 4) return true;
            if (first_ && available)
                std::memmove(storage.data(), storage.data() + first_, available);
            first_ = 0;
            end_ = available;
            const auto bytes = stream.read(std::span(storage).subspan(end_));
            if (bytes <= 0) return bytes < 0;
            end_ += bytes;
        }
    }
};
} // namespace service
