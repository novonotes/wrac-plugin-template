#pragma once

/*
    Live latency reporting for the VST3 wrapper. WRAC addition, not part of upstream
    clap-wrapper.

    CLAP fixes the reported latency for the lifetime of an activation, so a plug-in
    that changes its delay while processing has to request a restart. The wrapper
    can only announce that as kIoChanged | kLatencyChanged, because the request
    carries no reason. VST3 itself lets a host re-read getLatencySamples() on a bare
    kLatencyChanged, and some hosts do so without cycling activation.

    The WRAC host-latency-change extension (clapwrapper/wrac.h) hands the new value
    to the wrapper directly. This class carries it from the requesting thread to the
    main thread and remembers whether the host holds a value newer than the one CLAP
    reported at activation.

    The state and the host policy live here, and ClapAsVst3 only makes one-line calls
    into it, so that updates of the upstream wrapper keep merging cleanly.
*/

#include <atomic>
#include <cstdint>
#include <optional>
#include <string>

namespace Clap
{
class LiveLatency
{
 public:
  // [thread-safe, !audio-thread] Accepts a latency the plug-in already applies while
  // processing. Returns false when this host has to go through a CLAP restart instead.
  bool request(const std::string &hostName, uint32_t frames)
  {
    if (!hostRereadsLatencyWhileActive(hostName)) return false;
    _requested.store(frames);
    return true;
  }

  // [main-thread] Call before CLAP activation. Activation reports its own latency,
  // possibly at a new sample rate, so earlier requests and the published value no
  // longer apply. A request that arrives during activation is kept: it may be newer
  // than the value activation reports.
  void activating()
  {
    _requested.store(noRequest);
    _published = false;
  }

  // [main-thread] Consumes the pending request and returns the latency to publish to
  // the host, if there is one. `current` is the latency the host was last given.
  std::optional<uint32_t> take(bool active, uint32_t current)
  {
    const auto frames = _requested.exchange(noRequest);
    // While inactive nothing is published: the next activation reports the latency.
    if (frames == noRequest || !active || frames == current) return std::nullopt;
    _published = true;
    return static_cast<uint32_t>(frames);
  }

  // [main-thread] True while the host holds a value published since the last
  // activation. The CLAP latency extension still returns the activation value then,
  // so the wrapper must answer the host from its own copy.
  bool published() const
  {
    return _published;
  }

 private:
  static bool hostRereadsLatencyWhileActive(const std::string &hostName)
  {
#if WIN
    // FL Studio reads the new delay on kLatencyChanged without cycling activation,
    // and an I/O restart during playback can leave its input to the component silent.
    // This is the only host and OS where both were observed. Every other host keeps
    // the restart path it was validated with until it has been tested with this one.
    return hostName == "Fruity Wrapper";
#else
    (void)hostName;
    return false;
#endif
  }

  static constexpr int64_t noRequest = -1;
  std::atomic<int64_t> _requested{noRequest};
  bool _published = false;
};
}  // namespace Clap
