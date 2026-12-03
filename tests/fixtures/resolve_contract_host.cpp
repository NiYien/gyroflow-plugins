// SPDX-License-Identifier: GPL-3.0-or-later
#include "openfx_rotation_host.cpp"

extern "C" __declspec(dllexport) void fixture_resolve_color_source(
    void* instance, const char* source_path, double fps) {
    auto* e = static_cast<Effect*>(instance);
    auto properties = handle(e->properties);
    set_string(properties, "OfxImageEffectPropResolvePage", 0, "Color");
    set_string(properties, "OfxImageEffectPropSrcFilePath", 0, source_path);
    set_double(properties, kOfxImageEffectPropFrameRate, 0, fps);
    for (const auto& named_clip : e->clips) {
        auto cp = handle(named_clip.second->properties);
        set_double(cp, kOfxImageEffectPropFrameRate, 0, fps);
        set_double(cp, kOfxImageEffectPropUnmappedFrameRate, 0, fps);
    }
}

extern "C" __declspec(dllexport) int fixture_needs_syncing(void* instance) {
    auto* e = static_cast<Effect*>(instance);
    return integer(e->properties, "OfxPropParamSetNeedsSyncing", 0);
}

extern "C" __declspec(dllexport) int fixture_param_num_keys(void* instance, const char* name) {
    auto* e = static_cast<Effect*>(instance);
    auto found = e->parameters.params.find(name);
    if (found == e->parameters.params.end()) return -1;
    return static_cast<int>(found->second->double_keys.size());
}
