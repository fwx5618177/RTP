#pragma once

#include <csignal>

void run_server(const volatile std::sig_atomic_t& stopping);
