cmake_minimum_required(VERSION 3.14)
project(HashwebModulePlugin LANGUAGES CXX)

if(DEFINED ENV{LOGOS_MODULE_BUILDER_ROOT})
    include($ENV{LOGOS_MODULE_BUILDER_ROOT}/cmake/LogosModule.cmake)
else()
    message(FATAL_ERROR "LogosModule.cmake not found. LOGOS_MODULE_BUILDER_ROOT is not set.")
endif()

configure_file(${CMAKE_CURRENT_SOURCE_DIR}/metadata.json
               ${CMAKE_CURRENT_BINARY_DIR}/metadata.json COPYONLY)

logos_module(
    NAME hashweb_module
)

# ── Rust static library ───────────────────────────────────────────────────────
# The flake's preConfigure stages libhashweb_module.a into lib/; the cargo
# target dir is also searched for convenience when developing outside Nix.
find_library(LIBHASHWEB_MODULE
    NAMES libhashweb_module.a hashweb_module
    PATHS
        ${CMAKE_CURRENT_SOURCE_DIR}/lib
        ${CMAKE_CURRENT_SOURCE_DIR}/rust-lib/target/release
        ${CMAKE_CURRENT_SOURCE_DIR}/rust-lib/target/debug
    NO_DEFAULT_PATH
)

if(NOT LIBHASHWEB_MODULE)
    message(FATAL_ERROR
        "Rust static library (libhashweb_module.a) not found in ${CMAKE_CURRENT_SOURCE_DIR}/lib. "
        "Ensure the preConfigure hook staged the buildRustPackage output."
    )
endif()

message(STATUS "Found hashweb_module Rust static library: ${LIBHASHWEB_MODULE}")

# The Rust archive provides the logos_module_* exports the generated glue
# calls; its own lp_* undefineds resolve against the logos-protocol archive
# already in the plugin link (via logos-qt-sdk). Re-mention the protocol
# target after the Rust archive so single-pass linkers (GNU ld) see it later
# on the line — one protocol stack shared by the glue and the Rust code.
target_link_libraries(hashweb_module_module_plugin PRIVATE
    ${LIBHASHWEB_MODULE}
    logos-protocol::logos_protocol
)

if(APPLE)
    target_link_libraries(hashweb_module_module_plugin PRIVATE
        "-framework CoreFoundation"
        "-framework Security"
    )
else()
    target_link_libraries(hashweb_module_module_plugin PRIVATE pthread dl)
endif()
