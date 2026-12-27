# Visual Studio can receive an empty Release flag set from cmake-rs, and would
# not optimize anything. Keep an existing level (e.g. Ninja's /O2).
if(CMAKE_PROJECT_NAME STREQUAL "Opus"
   AND DEFINED CACHE{CMAKE_C_FLAGS_RELEASE}
   AND NOT "$CACHE{CMAKE_C_FLAGS_RELEASE}" MATCHES "(^| )[-/]O[12x]( |$)")
  set(CMAKE_C_FLAGS_RELEASE "$CACHE{CMAKE_C_FLAGS_RELEASE} /O2 /Ob2 /DNDEBUG"
      CACHE STRING "Flags used by the C compiler during RELEASE builds." FORCE)
endif()
