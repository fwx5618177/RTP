#include "transport.hpp"
#include <openssl/err.h>
#include <sys/socket.h>
#include <unistd.h>

#include <cerrno>
#include <cstdlib>
#include <stdexcept>
#include <string_view>

namespace transport {
Context server_context() {
    const char* ca = std::getenv("MEDIA_TLS_CA");
    const char* cert = std::getenv("MEDIA_TLS_CERT");
    const char* key = std::getenv("MEDIA_TLS_KEY");
    if (!ca && !cert && !key)
        return {nullptr, SSL_CTX_free};
    if (!ca || !cert || !key) {
        throw std::invalid_argument("set MEDIA_TLS_CA, MEDIA_TLS_CERT and MEDIA_TLS_KEY together");
    }
    Context context(SSL_CTX_new(TLS_server_method()), SSL_CTX_free);
    auto* ctx = context.get();
    if (!ctx || !SSL_CTX_set_min_proto_version(ctx, TLS1_3_VERSION) ||
        !SSL_CTX_load_verify_locations(ctx, ca, nullptr) ||
        !SSL_CTX_use_certificate_chain_file(ctx, cert) ||
        !SSL_CTX_use_PrivateKey_file(ctx, key, SSL_FILETYPE_PEM) ||
        !SSL_CTX_check_private_key(ctx) || !SSL_CTX_set_num_tickets(ctx, 0)) {
        throw std::runtime_error("invalid RTM1 TLS configuration");
    }
    SSL_CTX_set_verify(ctx, SSL_VERIFY_PEER | SSL_VERIFY_FAIL_IF_NO_PEER_CERT, nullptr);
    return context;
}

Connection::Connection(int fd, SSL_CTX* context) : fd_(fd) {
    if (context) {
        tls_.reset(SSL_new(context));
        if (!tls_ || !SSL_set_fd(tls_.get(), fd)) {
            throw std::runtime_error("could not initialize TLS connection");
        }
        SSL_set_accept_state(tls_.get());
    }
}
Connection::~Connection() {
    tls_.reset();
    close(fd_);
}
bool Connection::enable_groups(bool stereo) {
    // Two maximum-size snapshots plus TLS overhead. Apply this only to
    // authenticated multiplexed sockets, never to pending handshakes.
    const int size = (stereo ? 800 : 80) * 1024;
    return !setsockopt(fd_, SOL_SOCKET, SO_SNDBUF, &size, sizeof(size)) &&
           !setsockopt(fd_, SOL_SOCKET, SO_RCVBUF, &size, sizeof(size));
}
pollfd Connection::interest(bool reading, bool writing) const {
    short events = reading && !retry_write_ ? read_wait_ : 0;
    if (writing && read_wait_ != POLLOUT)
        events |= write_wait_;
    return {fd_, events, 0};
}
bool Connection::buffered() const {
    return tls_ && !retry_write_ && read_wait_ == POLLIN && SSL_pending(tls_.get()) > 0;
}
bool Connection::readable(short events) const {
    return (!retry_write_ && (events & read_wait_)) || buffered();
}
bool Connection::writable(short events) const {
    return read_wait_ != POLLOUT && (events & write_wait_);
}
int Connection::result(int bytes, short& wait) {
    if (bytes > 0)
        return bytes;
    if (!tls_) {
        return bytes < 0 && (errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR) ? -1 : 0;
    }
    switch (SSL_get_error(tls_.get(), bytes)) {
    case SSL_ERROR_WANT_READ:
        wait = POLLIN;
        return -1;
    case SSL_ERROR_WANT_WRITE:
        wait = POLLOUT;
        return -1;
    default:
        return 0;
    }
}
int Connection::read(std::span<std::uint8_t> data) {
    read_wait_ = POLLIN;
    if (tls_)
        ERR_clear_error();
    return result(tls_ ? SSL_read(tls_.get(), data.data(), static_cast<int>(data.size()))
                       : static_cast<int>(recv(fd_, data.data(), data.size(), 0)),
                  read_wait_);
}
int Connection::write(std::span<const std::uint8_t> data) {
    write_wait_ = POLLOUT;
    if (tls_)
        ERR_clear_error();
    int n = result(tls_ ? SSL_write(tls_.get(), data.data(), static_cast<int>(data.size()))
                        : static_cast<int>(send(fd_, data.data(), data.size(), 0)),
                   write_wait_);
    retry_write_ = tls_ && n < 0;
    return n;
}
} // namespace transport
