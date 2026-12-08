// Minimal ABI fixtures for exercising the real host persistence boundary.
class StateComponent final : public IComponent {
public:
    bool seek_on_save = false;
    int get_state_calls = 0;
    int set_state_calls = 0;
    std::array<uint8_t, 3> state{0x11, 0x22, 0x33};
    tresult PLUGIN_API queryInterface(const TUID, void** obj) override { *obj = nullptr; return kNoInterface; }
    uint32 PLUGIN_API addRef() override { return 1; }
    uint32 PLUGIN_API release() override { return 1; }
    tresult PLUGIN_API initialize(FUnknown*) override { return kResultOk; }
    tresult PLUGIN_API terminate() override { return kResultOk; }
    tresult PLUGIN_API getControllerClassId(TUID) override { return kResultFalse; }
    tresult PLUGIN_API setIoMode(IoMode) override { return kResultOk; }
    int32 PLUGIN_API getBusCount(MediaType, BusDirection) override { return 0; }
    tresult PLUGIN_API getBusInfo(MediaType, BusDirection, int32, BusInfo&) override { return kResultFalse; }
    tresult PLUGIN_API getRoutingInfo(RoutingInfo&, RoutingInfo&) override { return kNotImplemented; }
    tresult PLUGIN_API activateBus(MediaType, BusDirection, int32, TBool) override { return kResultOk; }
    tresult PLUGIN_API setActive(TBool) override { return kResultOk; }
    tresult PLUGIN_API getState(IBStream* stream) override {
        ++get_state_calls;
        if (seek_on_save) stream->seek(0, IBStream::kIBSeekSet, nullptr);
        return stream->write(state.data(), static_cast<int32>(state.size()), nullptr);
    }
    tresult PLUGIN_API setState(IBStream* stream) override {
        ++set_state_calls;
        int32 bytes_read = 0;
        const tresult result = stream->read(state.data(), static_cast<int32>(state.size()), &bytes_read);
        if (result != kResultOk || bytes_read != static_cast<int32>(state.size())) {
            return kResultFalse;
        }
        return kResultOk;
    }
};

class StateController final : public IEditController {
public:
    bool seek_on_save = false;
    int get_state_calls = 0;
    std::array<uint8_t, 2> state{0x44, 0x55};
    std::array<uint8_t, 3> component_state{};
    tresult PLUGIN_API queryInterface(const TUID, void** obj) override { *obj = nullptr; return kNoInterface; }
    uint32 PLUGIN_API addRef() override { return 1; }
    uint32 PLUGIN_API release() override { return 1; }
    tresult PLUGIN_API initialize(FUnknown*) override { return kResultOk; }
    tresult PLUGIN_API terminate() override { return kResultOk; }
    tresult PLUGIN_API getState(IBStream* stream) override {
        ++get_state_calls;
        if (seek_on_save) stream->seek(0, IBStream::kIBSeekSet, nullptr);
        return stream->write(state.data(), static_cast<int32>(state.size()), nullptr);
    }
    tresult PLUGIN_API setState(IBStream* stream) override {
        return stream->read(state.data(), static_cast<int32>(state.size()), nullptr);
    }
    tresult PLUGIN_API setComponentState(IBStream* stream) override {
        return stream->read(component_state.data(), static_cast<int32>(component_state.size()), nullptr);
    }
    int32 PLUGIN_API getParameterCount() override { return 0; }
    tresult PLUGIN_API getParameterInfo(int32, Vst::ParameterInfo&) override { return kResultFalse; }
    tresult PLUGIN_API getParamStringByValue(ParamID, ParamValue, String128) override { return kNotImplemented; }
    tresult PLUGIN_API getParamValueByString(ParamID, TChar*, ParamValue&) override { return kNotImplemented; }
    ParamValue PLUGIN_API normalizedParamToPlain(ParamID, ParamValue value) override { return value; }
    ParamValue PLUGIN_API plainParamToNormalized(ParamID, ParamValue value) override { return value; }
    ParamValue PLUGIN_API getParamNormalized(ParamID) override { return 0; }
    tresult PLUGIN_API setParamNormalized(ParamID, ParamValue) override { return kResultOk; }
    tresult PLUGIN_API setComponentHandler(IComponentHandler*) override { return kResultOk; }
    IPlugView* PLUGIN_API createView(FIDString) override { return nullptr; }
};

class LegacyBlobComponent final : public IComponent {
public:
    int set_state_calls = 0;
    std::array<uint8_t, 8> expected{1, 0, 0, 0, 0xAA, 0xBB, 0xCC, 0xDD};
    std::array<uint8_t, 8> restored{};
    tresult PLUGIN_API queryInterface(const TUID, void** obj) override { *obj = nullptr; return kNoInterface; }
    uint32 PLUGIN_API addRef() override { return 1; }
    uint32 PLUGIN_API release() override { return 1; }
    tresult PLUGIN_API initialize(FUnknown*) override { return kResultOk; }
    tresult PLUGIN_API terminate() override { return kResultOk; }
    tresult PLUGIN_API getControllerClassId(TUID) override { return kResultFalse; }
    tresult PLUGIN_API setIoMode(IoMode) override { return kResultOk; }
    int32 PLUGIN_API getBusCount(MediaType, BusDirection) override { return 0; }
    tresult PLUGIN_API getBusInfo(MediaType, BusDirection, int32, BusInfo&) override { return kResultFalse; }
    tresult PLUGIN_API getRoutingInfo(RoutingInfo&, RoutingInfo&) override { return kNotImplemented; }
    tresult PLUGIN_API activateBus(MediaType, BusDirection, int32, TBool) override { return kResultOk; }
    tresult PLUGIN_API setActive(TBool) override { return kResultOk; }
    tresult PLUGIN_API getState(IBStream*) override { return kNotImplemented; }
    tresult PLUGIN_API setState(IBStream* stream) override {
        ++set_state_calls;
        std::array<uint8_t, 8> buf{};
        int32 bytes_read = 0;
        if (stream->read(buf.data(), static_cast<int32>(buf.size()), &bytes_read) != kResultOk
            || bytes_read != static_cast<int32>(buf.size())
            || buf != expected)
        {
            return kResultFalse;
        }
        restored = buf;
        return kResultOk;
    }
};

class LegacyBlobController final : public IEditController {
public:
    std::array<uint8_t, 8> component_state{};
    tresult PLUGIN_API queryInterface(const TUID, void** obj) override { *obj = nullptr; return kNoInterface; }
    uint32 PLUGIN_API addRef() override { return 1; }
    uint32 PLUGIN_API release() override { return 1; }
    tresult PLUGIN_API initialize(FUnknown*) override { return kResultOk; }
    tresult PLUGIN_API terminate() override { return kResultOk; }
    tresult PLUGIN_API getState(IBStream*) override { return kNotImplemented; }
    tresult PLUGIN_API setState(IBStream*) override { return kNotImplemented; }
    tresult PLUGIN_API setComponentState(IBStream* stream) override {
        int32 bytes_read = 0;
        if (stream->read(component_state.data(), static_cast<int32>(component_state.size()), &bytes_read) != kResultOk
            || bytes_read != static_cast<int32>(component_state.size()))
        {
            return kResultFalse;
        }
        return kResultOk;
    }
    int32 PLUGIN_API getParameterCount() override { return 0; }
    tresult PLUGIN_API getParameterInfo(int32, Vst::ParameterInfo&) override { return kResultFalse; }
    tresult PLUGIN_API getParamStringByValue(ParamID, ParamValue, String128) override { return kNotImplemented; }
    tresult PLUGIN_API getParamValueByString(ParamID, TChar*, ParamValue&) override { return kNotImplemented; }
    ParamValue PLUGIN_API normalizedParamToPlain(ParamID, ParamValue value) override { return value; }
    ParamValue PLUGIN_API plainParamToNormalized(ParamID, ParamValue value) override { return value; }
    ParamValue PLUGIN_API getParamNormalized(ParamID) override { return 0; }
    tresult PLUGIN_API setParamNormalized(ParamID, ParamValue) override { return kResultOk; }
    tresult PLUGIN_API setComponentHandler(IComponentHandler*) override { return kResultOk; }
    IPlugView* PLUGIN_API createView(FIDString) override { return nullptr; }
};

static void test_native_state_streams(bool component_seeks, bool controller_seeks) {
    StateComponent component;
    StateController controller;
    component.seek_on_save = component_seeks;
    controller.seek_on_save = controller_seeks;
    RackVST3Plugin plugin;
    plugin.component = &component;
    plugin.controller = &controller;
    plugin.separate_controller = true;

    const std::array<uint8_t, 17> expected{
        'R', 'K', 'V', '3', 1, 0, 0, 0,
        3, 0, 0, 0,
        0x11, 0x22, 0x33,
        0x44, 0x55
    };
    require(rack_vst3_plugin_get_state_size(&plugin) == 17, "native state size must include magic header and independent component and controller payloads");
    std::array<uint8_t, 17> bytes{};
    size_t size = bytes.size();
    require(rack_vst3_plugin_get_state(&plugin, bytes.data(), &size) == RACK_VST3_OK, "native state capture");
    require(size == expected.size() && bytes == expected, "seeking within a plugin state stream must not overwrite host framing or another state");
    component.state.fill(0);
    controller.state.fill(0);
    plugin.dirty.store(true, std::memory_order_release);
    require(rack_vst3_plugin_set_state(&plugin, bytes.data(), size) == RACK_VST3_OK, "native state restore");
    require(component.state == std::array<uint8_t, 3>{0x11, 0x22, 0x33}, "component state round trip");
    require(controller.state == std::array<uint8_t, 2>{0x44, 0x55}, "controller state round trip");
    require(controller.component_state == component.state, "controller receives the restored component state");
    require(!plugin.dirty.load(std::memory_order_acquire), "magicked state restore clears dirty flag");
}

static void test_native_state_framing_compat() {
    // 1. Legacy un-magicked framed blob compatibility
    {
        StateComponent component;
        StateController controller;
        RackVST3Plugin plugin;
        plugin.component = &component;
        plugin.controller = &controller;
        plugin.separate_controller = true;
        component.state.fill(0);
        controller.state.fill(0);
        plugin.dirty.store(true, std::memory_order_release);

        const std::array<uint8_t, 9> legacy_framed{3, 0, 0, 0, 0x11, 0x22, 0x33, 0x44, 0x55};
        require(rack_vst3_plugin_set_state(&plugin, legacy_framed.data(), legacy_framed.size()) == RACK_VST3_OK,
            "legacy un-magicked framed blob must restore");
        require(component.state == std::array<uint8_t, 3>{0x11, 0x22, 0x33}, "legacy framed component state");
        require(controller.state == std::array<uint8_t, 2>{0x44, 0x55}, "legacy framed controller state");
        require(controller.component_state == component.state, "legacy framed controller component state");
        require(!plugin.dirty.load(std::memory_order_acquire), "legacy framed restore clears dirty flag");
    }

    // 2. Corrupted magicked state must NOT fall back to legacy
    {
        StateComponent component;
        StateController controller;
        RackVST3Plugin plugin;
        plugin.component = &component;
        plugin.controller = &controller;
        plugin.separate_controller = true;

        // component_size = 99 > remaining (2)
        const std::array<uint8_t, 14> bad_len{
            'R', 'K', 'V', '3', 1, 0, 0, 0,
            99, 0, 0, 0,
            0x11, 0x22
        };
        require(rack_vst3_plugin_set_state(&plugin, bad_len.data(), bad_len.size()) == RACK_VST3_ERROR_INVALID_PARAM,
            "corrupted magicked length must fail with INVALID_PARAM");
        require(component.set_state_calls == 0, "corrupted magicked length must not invoke legacy fallback");

        // Truncated after magic (no u32 component_size)
        const std::array<uint8_t, 10> truncated{'R', 'K', 'V', '3', 1, 0, 0, 0, 1, 2};
        require(rack_vst3_plugin_set_state(&plugin, truncated.data(), truncated.size()) == RACK_VST3_ERROR_INVALID_PARAM,
            "truncated magicked header must fail with INVALID_PARAM");
        require(component.set_state_calls == 0, "truncated magicked header must not invoke legacy fallback");

        // Valid magicked header, but component payload too short for StateComponent (2 < 3)
        const std::array<uint8_t, 14> bad_component{
            'R', 'K', 'V', '3', 1, 0, 0, 0,
            2, 0, 0, 0,
            0x11, 0x22
        };
        require(rack_vst3_plugin_set_state(&plugin, bad_component.data(), bad_component.size()) == RACK_VST3_ERROR_NOT_SUPPORTED,
            "failed component setState on magicked payload must not fall back");
        require(component.set_state_calls == 1, "magicked payload must call component setState exactly once");
    }

    // 3. Raw legacy blob whose first 4 LE bytes (1) <= size - 4 (4) falls back cleanly and clears dirty
    {
        LegacyBlobComponent component;
        LegacyBlobController controller;
        RackVST3Plugin plugin;
        plugin.component = &component;
        plugin.controller = &controller;
        plugin.separate_controller = true;
        plugin.dirty.store(true, std::memory_order_release);

        const std::array<uint8_t, 8> raw_legacy{1, 0, 0, 0, 0xAA, 0xBB, 0xCC, 0xDD};
        require(rack_vst3_plugin_set_state(&plugin, raw_legacy.data(), raw_legacy.size()) == RACK_VST3_OK,
            "raw legacy blob with small leading u32 must fall back cleanly");
        require(component.set_state_calls == 2, "un-magicked framed attempt failed then legacy fallback succeeded");
        require(component.restored == raw_legacy, "raw legacy blob component state restored");
        require(controller.component_state == raw_legacy, "raw legacy blob controller component state restored");
        require(!plugin.dirty.load(std::memory_order_acquire), "legacy fallback restore clears dirty flag");
    }
}

static void test_single_pass_copy_state() {
    StateComponent component;
    StateController controller;
    RackVST3Plugin plugin;
    plugin.component = &component;
    plugin.controller = &controller;
    plugin.separate_controller = true;

    std::vector<uint8_t> captured;
    auto sink = [](void* context, const uint8_t* data, size_t size) -> int {
        auto* out = static_cast<std::vector<uint8_t>*>(context);
        out->assign(data, data + size);
        return RACK_VST3_OK;
    };

    require(rack_vst3_plugin_copy_state(&plugin, sink, &captured) == RACK_VST3_OK,
        "single-pass copy_state must succeed");
    require(component.get_state_calls == 1, "single-pass copy_state must call component getState exactly once");
    require(controller.get_state_calls == 1, "single-pass copy_state must call controller getState exactly once");
    const std::vector<uint8_t> expected{
        'R', 'K', 'V', '3', 1, 0, 0, 0,
        3, 0, 0, 0,
        0x11, 0x22, 0x33,
        0x44, 0x55
    };
    require(captured == expected, "single-pass copy_state must emit magicked framed payload");

    // Verify callback error propagation without extra getState calls
    auto failing_sink = [](void*, const uint8_t*, size_t) -> int {
        return RACK_VST3_ERROR_INVALID_PARAM;
    };
    require(rack_vst3_plugin_copy_state(&plugin, failing_sink, nullptr) == RACK_VST3_ERROR_INVALID_PARAM,
        "copy_state must propagate callback error");
    require(component.get_state_calls == 2, "failing callback must still only serialize once");
    require(controller.get_state_calls == 2, "failing callback must still only serialize controller once");
}
