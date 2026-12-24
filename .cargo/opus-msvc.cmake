# Match Rust's +crt-static. Opus otherwise overrides the CMake runtime
# selection with the DLL runtime, even if cmake-rs passed /MT.
if(CMAKE_PROJECT_NAME STREQUAL "Opus")
  set(OPUS_STATIC_RUNTIME ON CACHE BOOL "Link libopus against the static MSVC runtime" FORCE)
  # Visual Studio can receive an empty Release flag set from cmake-rs.
  # Keep an existing optimization level (e.g. Ninja's /O2).
  if(DEFINED CACHE{CMAKE_C_FLAGS_RELEASE}
     AND NOT "$CACHE{CMAKE_C_FLAGS_RELEASE}" MATCHES "(^| )[-/]O[12x]( |$)")
    set(CMAKE_C_FLAGS_RELEASE "$CACHE{CMAKE_C_FLAGS_RELEASE} /O2 /Ob2 /DNDEBUG"
        CACHE STRING "Flags used by the C compiler during RELEASE builds." FORCE)
  endif()
endif()
