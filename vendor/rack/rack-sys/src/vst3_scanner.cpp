#include "rack_vst3.h"
#include "public.sdk/source/vst/hosting/module.h"
#include "public.sdk/source/vst/hosting/plugprovider.h"
#include "pluginterfaces/vst/ivstaudioprocessor.h"
#include "pluginterfaces/vst/ivstcomponent.h"

#include <vector>
#include <string>
#include <algorithm>
#include <cstring>

#if defined(__APPLE__)
    #include <CoreFoundation/CoreFoundation.h>
    #include <dirent.h>
    #include <sys/stat.h>
#elif defined(_WIN32)
    #include <windows.h>
    #include <shlobj.h>
#else
    #include <unistd.h>
    #include <pwd.h>
    #include <dirent.h>
    #include <sys/stat.h>
#endif

using namespace VST3;
using namespace Steinberg;
using namespace Steinberg::Vst;

// Internal scanner state
struct RackVST3Scanner {
    std::vector<std::string> search_paths;
    bool include_system_paths = false;
};

#if defined(_WIN32)
static std::wstring utf8_to_wide(const std::string& value) {
    if (value.empty()) return {};
    const int count = MultiByteToWideChar(
        CP_UTF8, MB_ERR_INVALID_CHARS, value.data(), static_cast<int>(value.size()), nullptr, 0);
    if (count <= 0) return {};
    std::wstring result(static_cast<size_t>(count), L'\0');
    MultiByteToWideChar(
        CP_UTF8, MB_ERR_INVALID_CHARS, value.data(), static_cast<int>(value.size()),
        result.data(), count);
    return result;
}

static std::string wide_to_utf8(const std::wstring& value) {
    if (value.empty()) return {};
    const int count = WideCharToMultiByte(
        CP_UTF8, WC_ERR_INVALID_CHARS, value.data(), static_cast<int>(value.size()),
        nullptr, 0, nullptr, nullptr);
    if (count <= 0) return {};
    std::string result(static_cast<size_t>(count), '\0');
    WideCharToMultiByte(
        CP_UTF8, WC_ERR_INVALID_CHARS, value.data(), static_cast<int>(value.size()),
        result.data(), count, nullptr, nullptr);
    return result;
}

static std::wstring extended_path(std::wstring path) {
    if (path.rfind(L"\\\\?\\", 0) == 0 || path.size() < MAX_PATH - 16) return path;
    if (path.rfind(L"\\\\", 0) == 0) return L"\\\\?\\UNC\\" + path.substr(2);
    return L"\\\\?\\" + path;
}
#endif

static void copy_utf8_cstr(char* dst, size_t dst_size, const std::string& src) {
    if (!dst || dst_size == 0) return;
    size_t len = std::min(src.size(), dst_size - 1);
    if (len < src.size()) {
        while (len > 0 && (static_cast<unsigned char>(src[len]) & 0xC0u) == 0x80u) {
            --len;
        }
    }
    if (len > 0) std::memcpy(dst, src.data(), len);
    dst[len] = '\0';
}

static bool has_vst3_extension(const std::string& path) {
    if (path.size() < 5) return false;
    const size_t offset = path.size() - 5;
    return (path[offset] == '.'
        && (path[offset + 1] == 'v' || path[offset + 1] == 'V')
        && (path[offset + 2] == 's' || path[offset + 2] == 'S')
        && (path[offset + 3] == 't' || path[offset + 3] == 'T')
        && path[offset + 4] == '3');
}

// Helper: Scan a directory (or single .vst3 bundle/DLL) for .vst3 bundles/folders
// Returns list of full paths to .vst3 bundles found
static std::vector<std::string> scan_directory_for_vst3(const std::string& dir_path) {
    std::vector<std::string> vst3_paths;

#if defined(_WIN32)
    if (has_vst3_extension(dir_path)) {
        std::wstring target = extended_path(utf8_to_wide(dir_path));
        if (!target.empty()) {
            const DWORD attrs = GetFileAttributesW(target.c_str());
            if (attrs != INVALID_FILE_ATTRIBUTES) {
                vst3_paths.push_back(dir_path);
                return vst3_paths;
            }
        }
    }
    // Windows implementation
    std::wstring directory = extended_path(utf8_to_wide(dir_path));
    if (directory.empty()) return vst3_paths;
    if (directory.back() != L'\\' && directory.back() != L'/') directory.push_back(L'\\');
    const std::wstring search_path = directory + L"*.vst3";
    WIN32_FIND_DATAW find_data{};
    HANDLE find_handle = FindFirstFileW(search_path.c_str(), &find_data);

    if (find_handle != INVALID_HANDLE_VALUE) {
        do {
            // Windows VST3 modules may be either directory bundles or a
            // single PE DLL whose extension is .vst3. Both are valid and are
            // accepted by Steinberg's Hosting::Module loader.
            const std::wstring full_path = directory + find_data.cFileName;
            vst3_paths.push_back(wide_to_utf8(full_path));
        } while (FindNextFileW(find_handle, &find_data));
        FindClose(find_handle);
    }
#else
    // macOS/Linux implementation using dirent
    DIR* dir = opendir(dir_path.c_str());
    if (!dir) {
        return vst3_paths;
    }

    struct dirent* entry;
    while ((entry = readdir(dir)) != nullptr) {
        std::string name = entry->d_name;

        // Skip . and ..
        if (name == "." || name == "..") {
            continue;
        }

        // Check for .vst3 extension
        if (name.length() > 5 && name.substr(name.length() - 5) == ".vst3") {
            std::string full_path = dir_path + "/" + name;

            // Verify it's a directory (VST3 bundles are folders on macOS/Linux)
            struct stat st;
            if (stat(full_path.c_str(), &st) == 0 && S_ISDIR(st.st_mode)) {
                vst3_paths.push_back(full_path);
            }
        }
    }

    closedir(dir);
#endif

    return vst3_paths;
}

// Helper: Get default VST3 plugin paths for the current platform
static std::vector<std::string> get_default_vst3_paths() {
    std::vector<std::string> paths;

#if defined(__APPLE__)
    // macOS paths
    paths.push_back("/Library/Audio/Plug-Ins/VST3");

    // User library
    const char* home = getenv("HOME");
    if (home) {
        std::string user_path = std::string(home) + "/Library/Audio/Plug-Ins/VST3";
        paths.push_back(user_path);
    }

#elif defined(_WIN32)
    // Windows paths
    wchar_t common_files[MAX_PATH]{};
    if (SUCCEEDED(SHGetFolderPathW(NULL, CSIDL_PROGRAM_FILES_COMMON, NULL, 0, common_files))) {
        paths.push_back(wide_to_utf8(std::wstring(common_files) + L"\\VST3"));
    }

#else
    // Linux paths
    paths.push_back("/usr/lib/vst3");
    paths.push_back("/usr/local/lib/vst3");

    // User home
    const char* home = getenv("HOME");
    if (home) {
        std::string user_path = std::string(home) + "/.vst3";
        paths.push_back(user_path);
    }
#endif

    return paths;
}

// Helper: Convert VST3 UID to hex string
static std::string uid_to_string(const VST3::UID& uid) {
    return uid.toString();
}

// Helper: Determine plugin type from subcategories
static RackVST3PluginType determine_plugin_type(const std::string& subcategories) {
    if (subcategories.find("Instrument") != std::string::npos) {
        return RACK_VST3_TYPE_INSTRUMENT;
    } else if (subcategories.find("Analyzer") != std::string::npos) {
        return RACK_VST3_TYPE_ANALYZER;
    } else if (subcategories.find("Spatial") != std::string::npos) {
        return RACK_VST3_TYPE_SPATIAL;
    } else if (subcategories.find("Fx") != std::string::npos) {
        return RACK_VST3_TYPE_EFFECT;
    }
    return RACK_VST3_TYPE_OTHER;
}

// ============================================================================
// Scanner Implementation
// ============================================================================

RackVST3Scanner* rack_vst3_scanner_new(void) {
    try {
        return new(std::nothrow) RackVST3Scanner();
    } catch (...) {
        return nullptr;
    }
}

void rack_vst3_scanner_free(RackVST3Scanner* scanner) {
    try {
        delete scanner;
    } catch (...) {
    }
}

int rack_vst3_scanner_add_path(RackVST3Scanner* scanner, const char* path) {
    if (!scanner || !path) {
        return RACK_VST3_ERROR_INVALID_PARAM;
    }
    try {
        scanner->search_paths.push_back(path);
        return RACK_VST3_OK;
    } catch (...) {
        return RACK_VST3_ERROR_GENERIC;
    }
}

int rack_vst3_scanner_add_default_paths(RackVST3Scanner* scanner) {
    if (!scanner) {
        return RACK_VST3_ERROR_INVALID_PARAM;
    }
    try {
        auto paths = get_default_vst3_paths();
        scanner->include_system_paths = true;
        scanner->search_paths.insert(scanner->search_paths.end(), paths.begin(), paths.end());
        return RACK_VST3_OK;
    } catch (...) {
        return RACK_VST3_ERROR_GENERIC;
    }
}

int rack_vst3_scanner_scan(RackVST3Scanner* scanner, RackVST3PluginInfo* plugins, size_t max_plugins) {
    if (!scanner) {
        return RACK_VST3_ERROR_INVALID_PARAM;
    }
    try {

    bool count_only = (plugins == nullptr);
    size_t count = 0;

    // Determine which paths to scan
    std::vector<std::string> paths_to_scan = scanner->search_paths;
    if (paths_to_scan.empty()) {
        // No custom paths - use system defaults
        paths_to_scan = get_default_vst3_paths();
    }

    // Collect all module paths by scanning directories for .vst3 bundles
    std::vector<std::string> module_paths;

    for (const auto& search_path : paths_to_scan) {
        auto found_bundles = scan_directory_for_vst3(search_path);
        module_paths.insert(module_paths.end(), found_bundles.begin(), found_bundles.end());
    }

    // Explicit paths define the scan boundary. In particular, scan_path must
    // not load unrelated system modules inside a candidate's probe process.
    if (scanner->search_paths.empty() || scanner->include_system_paths) {
        auto system_modules = Hosting::Module::getModulePaths();
        module_paths.insert(module_paths.end(), system_modules.begin(), system_modules.end());
    }

    // Remove duplicates (in case same plugin is in both custom and system paths)
    std::sort(module_paths.begin(), module_paths.end());
    module_paths.erase(std::unique(module_paths.begin(), module_paths.end()), module_paths.end());

    // Scan all found modules
    for (const auto& module_path : module_paths) {
        std::string error_description;
        auto module = Hosting::Module::create(module_path, error_description);

        if (!module) {
            // Failed to load module, skip it
            continue;
        }

        const auto& factory = module->getFactory();
        auto class_infos = factory.classInfos();

        // Enumerate all classes in this module
        for (const auto& class_info : class_infos) {
            // Only process audio effect classes
            if (class_info.category() != kVstAudioEffectClass) {
                continue;
            }

            // If we're just counting, increment and continue
            if (count_only) {
                count++;
                continue;
            }

            // If array is full, continue counting but don't fill
            if (count >= max_plugins) {
                count++;
                continue;
            }

            // Fill in plugin info
            RackVST3PluginInfo& info = plugins[count];
            std::memset(&info, 0, sizeof(info));

            // Name
            std::string name = class_info.name();
            copy_utf8_cstr(info.name, sizeof(info.name), name);

            // Manufacturer
            std::string vendor = class_info.vendor();
            if (vendor.empty()) {
                vendor = factory.info().vendor();
            }
            copy_utf8_cstr(info.manufacturer, sizeof(info.manufacturer), vendor);

            // Path (full path to the .vst3 bundle/folder)
            copy_utf8_cstr(info.path, sizeof(info.path), module_path);

            // Unique ID (UID as hex string)
            std::string uid_str = uid_to_string(class_info.ID());
            copy_utf8_cstr(info.unique_id, sizeof(info.unique_id), uid_str);

            // Version - parse version string (e.g., "1.0.0" or "1.2.3.4") to uint32_t
            // Format: major.minor.patch.build -> pack into uint32_t
            std::string version_str = class_info.version();
            uint32_t version = 0;
            if (!version_str.empty()) {
                int major = 0, minor = 0, patch = 0, build = 0;
                // Try to parse up to 4 components
                int parsed = sscanf(version_str.c_str(), "%d.%d.%d.%d", &major, &minor, &patch, &build);
                if (parsed >= 1) {
                    // Clamp each component to valid byte range [0, 255]
                    // This prevents integer overflow and handles negative/oversized values
                    auto clamp_byte = [](int val) -> uint8_t {
                        return static_cast<uint8_t>(std::max(0, std::min(255, val)));
                    };

                    uint8_t major_byte = clamp_byte(major);
                    uint8_t minor_byte = clamp_byte(minor);
                    uint8_t patch_byte = clamp_byte(patch);
                    uint8_t build_byte = clamp_byte(build);

                    // Pack into uint32_t: major(8) | minor(8) | patch(8) | build(8)
                    version = (static_cast<uint32_t>(major_byte) << 24) |
                             (static_cast<uint32_t>(minor_byte) << 16) |
                             (static_cast<uint32_t>(patch_byte) << 8) |
                             static_cast<uint32_t>(build_byte);
                }
            }
            info.version = version;

            // Type (from subcategories)
            std::string subcategories = class_info.subCategoriesString();
            info.plugin_type = determine_plugin_type(subcategories);

            // Category (subcategories string)
            copy_utf8_cstr(info.category, sizeof(info.category), subcategories);

            count++;
        }
    }

    return static_cast<int>(count);
    } catch (...) {
        return RACK_VST3_ERROR_GENERIC;
    }
}
