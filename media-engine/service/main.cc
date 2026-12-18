#include "server.hpp"

#include <exception>
#include <iostream>

namespace {
volatile std::sig_atomic_t stopping = 0;

void stop(int) {
    stopping = 1;
}
} // namespace

int main() {
    std::signal(SIGPIPE, SIG_IGN);
    std::signal(SIGINT, stop);
    std::signal(SIGTERM, stop);
    try {
        run_server(stopping);
    } catch (const std::exception& failure) {
        std::cerr << "rtp-media: " << failure.what() << '\n';
        return 1;
    }
}
