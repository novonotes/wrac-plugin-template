// Studio Pro 8.1.2 on Windows queries latency after switching to offline mode
// and before reactivation, then renders without another query. Exercise that
// sequence and latency changes with the WRAC Gain state and a VST3 SDK host.
//
// The optional second argument selects the host the wrapper sees. With
// "fl-studio" a latency change while active is published without reactivation.
// Any other host gets the CLAP restart, which is the path every host took before
// live latency existed and must keep working.
#include "public.sdk/source/vst/hosting/module.h"
#include "public.sdk/source/vst/hosting/hostclasses.h"
#include "public.sdk/source/common/memorystream.h"
#include "pluginterfaces/base/funknownimpl.h"
#include "pluginterfaces/base/ustring.h"
#include "pluginterfaces/vst/ivstcomponent.h"
#include "pluginterfaces/vst/ivstaudioprocessor.h"
#include "pluginterfaces/vst/ivsteditcontroller.h"
#include "pluginterfaces/vst/vstspeaker.h"

#include <windows.h>

#include <cstdio>
#include <stdexcept>
#include <string>

using namespace Steinberg;
using namespace Steinberg::Vst;

struct FlStudioHost : HostApplication
{
  tresult PLUGIN_API getName(String128 name) override
  {
    UString(name, 128).fromAscii("Fruity Wrapper");
    return kResultOk;
  }
};

struct Handler : U::Implements<U::Directly<IComponentHandler>>
{
  int32 flags = 0;
  // Set while the test wants the latency queried from inside the notification,
  // as FL Studio does. Left null otherwise: a query while inactive changes what
  // the wrapper reports on the next activation.
  IAudioProcessor *processor = nullptr;
  int64 latencyInNotification = -1;
  tresult PLUGIN_API beginEdit(ParamID) override { return kResultOk; }
  tresult PLUGIN_API performEdit(ParamID, ParamValue) override { return kResultOk; }
  tresult PLUGIN_API endEdit(ParamID) override { return kResultOk; }
  tresult PLUGIN_API restartComponent(int32 value) override
  {
    flags |= value;
    if ((value & kLatencyChanged) && processor)
      latencyInNotification = processor->getLatencySamples();
    return kResultOk;
  }
};

static void require(bool condition, const char *message)
{
  if (!condition) throw std::runtime_error(message);
}

static void setLatency(IComponent *component, uint32 frames)
{
  std::string state = "{\"gain\":1.0,\"bypass\":false,\"editor_page\":\"controls\",\"latency_frames\":" +
                      std::to_string(frames) + "}";
  MemoryStream stream(state.data(), static_cast<TSize>(state.size()));
  require(component->setState(&stream) == kResultOk, "state load failed");
}

static void waitForLatencyNotification(Handler &handler)
{
  // The wrapper delivers CLAP restart requests on its Windows message timer.
  const auto deadline = GetTickCount64() + 2000;
  while (!(handler.flags & kLatencyChanged) && GetTickCount64() < deadline)
  {
    MSG message{};
    while (PeekMessageW(&message, nullptr, 0, 0, PM_REMOVE))
      DispatchMessageW(&message);
    Sleep(1);
  }
  require(handler.flags & kLatencyChanged, "missing deferred latency notification");
}

int main(int argc, char **argv)
{
  try
  {
    require(argc == 2 || argc == 3, "usage: vst3_latency_cache <WRAC Gain.vst3> [fl-studio]");
    const bool flStudio = argc == 3 && std::string(argv[2]) == "fl-studio";
    require(argc == 2 || flStudio, "unknown host");
    std::string error;
    auto module = VST3::Hosting::Module::create(argv[1], error);
    if (!module) throw std::runtime_error(error);
    IPtr<HostApplication> host =
        flStudio ? owned<HostApplication>(new FlStudioHost()) : owned(new HostApplication());
    auto handler = owned(new Handler());
    auto &factory = module->getFactory();
    factory.setHostContext(host);
    auto classes = factory.classInfos();
    require(!classes.empty(), "no plugin classes");
    auto component = factory.createInstance<IComponent>(classes[0].ID());
    require(component && component->initialize(host) == kResultOk, "component initialization failed");
    auto processor = U::cast<IAudioProcessor>(component);
    auto controller = U::cast<IEditController>(component);
    require(processor && controller, "missing plugin interfaces");
    require(controller->setComponentHandler(handler) == kResultOk, "handler setup failed");
    SpeakerArrangement stereo = SpeakerArr::kStereo;
    require(processor->setBusArrangements(&stereo, 1, &stereo, 1) == kResultOk, "stereo setup failed");
    require(component->activateBus(kAudio, kInput, 0, true) == kResultOk, "input activation failed");
    require(component->activateBus(kAudio, kOutput, 0, true) == kResultOk, "output activation failed");
    ProcessSetup setup{kRealtime, kSample32, 512, 44100.0};
    require(processor->setupProcessing(setup) == kResultOk, "realtime setup failed");

    // No value is known before the first activation. The host must be notified
    // once the plugin can provide its actual latency.
    setLatency(component, 256);
    require(processor->getLatencySamples() == 0, "initial inactive latency is not zero");
    handler->flags = 0;
    require(component->setActive(true) == kResultOk, "first activation failed");
    require(handler->flags & kLatencyChanged, "missing first latency notification");
    // The host never queried while active: deactivation must still retain 256.
    require(component->setActive(false) == kResultOk, "first deactivation failed");
    require(processor->getLatencySamples() == 256, "inactive latency was not cached on activation");
    setup.processMode = kOffline;
    require(processor->setupProcessing(setup) == kResultOk, "offline setup failed");
    require(processor->getLatencySamples() == 256, "offline setup lost cached latency");
    handler->flags = 0;
    require(component->setActive(true) == kResultOk, "offline activation failed");
    require(handler->flags & kLatencyChanged, "missing latency notification after inactive query");
    require(processor->getLatencySamples() == 256, "offline active latency mismatch");

    require(component->setActive(false) == kResultOk, "offline deactivation failed");
    setLatency(component, 4096);
    require(processor->getLatencySamples() == 256, "inactive query did not return the last known value");
    handler->flags = 0;
    require(component->setActive(true) == kResultOk, "changed-latency activation failed");
    require(handler->flags & kLatencyChanged, "missing changed-latency notification");
    require(component->setActive(false) == kResultOk, "changed-latency deactivation failed");
    require(processor->getLatencySamples() == 4096, "updated latency was not cached");
    setLatency(component, 0);
    require(component->setActive(true) == kResultOk, "zero-latency activation failed");
    require(processor->getLatencySamples() == 0, "zero-latency update failed");

    if (flStudio)
    {
      // FL Studio queries the new latency from inside the kLatencyChanged
      // notification and does not reactivate, so the value must already be in
      // place when the notification goes out.
      handler->processor = processor;
      for (const auto frames : {64u, 0u, 64u})
      {
        handler->flags = 0;
        handler->latencyInNotification = -1;
        setLatency(component, frames);
        waitForLatencyNotification(*handler);
        require(!(handler->flags & kIoChanged), "live latency request also announced an I/O change");
        require(handler->latencyInNotification == frames,
                "live latency was not in place during the notification");
        require(processor->getLatencySamples() == frames, "active latency was not updated");
      }
      handler->processor = nullptr;

      // The host now holds the live 64 while the activation reported 0. Going back
      // to 0 while inactive is no change from the plugin's point of view, so the
      // wrapper has to tell the host. No latency query in between: it would make
      // the wrapper notify for a different reason.
      require(component->setActive(false) == kResultOk, "live-latency deactivation failed");
      setLatency(component, 0);
      handler->flags = 0;
      require(component->setActive(true) == kResultOk, "live-latency reactivation failed");
      require(handler->flags & kLatencyChanged, "host kept a stale live latency after reactivation");
      require(processor->getLatencySamples() == 0, "reactivation did not restore the CLAP latency");
    }
    else
    {
      // Without live latency support the change is announced as a restart and the
      // reported value stays fixed until the host reactivates.
      handler->flags = 0;
      setLatency(component, 64);
      waitForLatencyNotification(*handler);
      require(handler->flags & kIoChanged, "restart request did not announce an I/O change");
      require(processor->getLatencySamples() == 0, "latency changed without reactivation");
      require(component->setActive(false) == kResultOk, "restart deactivation failed");
      require(component->setActive(true) == kResultOk, "restart activation failed");
      require(processor->getLatencySamples() == 64, "restart did not update the latency");
      require(component->setActive(false) == kResultOk, "restart cleanup deactivation failed");
      setLatency(component, 0);
      require(component->setActive(true) == kResultOk, "restart cleanup activation failed");
    }

    require(component->setActive(false) == kResultOk, "final deactivation failed");
    require(processor->getLatencySamples() == 0, "zero latency was not cached");

    require(controller->setComponentHandler(nullptr) == kResultOk, "handler removal failed");
    require(component->terminate() == kResultOk, "component termination failed");
    std::puts("VST3 latency cache regression passed");
    return 0;
  }
  catch (const std::exception &e)
  {
    std::fprintf(stderr, "FAIL: %s\n", e.what());
    return 1;
  }
}
