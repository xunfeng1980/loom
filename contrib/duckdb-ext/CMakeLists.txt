cmake_minimum_required(VERSION 3.22)
project(loom_duckdb_extension CXX)

# ---------------------------------------------------------------------------
# C++17 required (the pinned DuckDB headers use C++17 features)
# ---------------------------------------------------------------------------
set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)

# ---------------------------------------------------------------------------
# Paths
#
# CMAKE_SOURCE_DIR = <repo>/contrib/duckdb-ext   (because cmake -S contrib/duckdb-ext)
# Workspace Cargo.toml is two directories up.
# ---------------------------------------------------------------------------
set(WORKSPACE_ROOT "${CMAKE_SOURCE_DIR}/../..")
set(WORKSPACE_CARGO_TOML "${WORKSPACE_ROOT}/Cargo.toml")
if(DEFINED ENV{CARGO_TARGET_DIR})
    get_filename_component(LOOM_CARGO_TARGET_DIR "$ENV{CARGO_TARGET_DIR}" ABSOLUTE BASE_DIR "${WORKSPACE_ROOT}")
else()
    set(LOOM_CARGO_TARGET_DIR "${WORKSPACE_ROOT}/target")
endif()
set(LIBLOOM_DUCKDB "${LOOM_CARGO_TARGET_DIR}/release/libloom_duckdb.a")
set(DUCKDB_VERSION v1.5.3)

# The public amalgamation omits logical operators and planner callbacks.
# The pinned source distribution includes DuckDB's own headers. We use only
# those headers and do not build or link the Python binding.
include(FetchContent)
if(POLICY CMP0135)
    cmake_policy(SET CMP0135 NEW)
endif()
FetchContent_Declare(duckdb_headers
    URL "https://files.pythonhosted.org/packages/69/00/d579dcb2a536b6ea3a2563cdad6844f77d81a9b2d4b22a858097f2468acf/duckdb-1.5.3.tar.gz"
    URL_HASH SHA256=df39428eb130faa35ae96fd35245bdeae6ecf43936250b116b5fead568eb9f16
    TLS_VERIFY ON
    SOURCE_SUBDIR external/duckdb/src/include
)
FetchContent_MakeAvailable(duckdb_headers)

# ---------------------------------------------------------------------------
# Step 1: cargo build trigger — ensures the extension staticlib is fresh before link.
# D-03: the staticlib must be rebuilt before the C++ extension links against it.
# ---------------------------------------------------------------------------
option(LOOM_UDF_JIT "Compile verified scalar expressions, decode programs and L2S1 plans with LLVM" OFF)
set(LOOM_DUCKDB_FEATURES --no-default-features)
if(LOOM_UDF_JIT)
    list(APPEND LOOM_DUCKDB_FEATURES --features jit)
endif()
add_custom_target(loom_duckdb_build ALL
    BYPRODUCTS "${LIBLOOM_DUCKDB}"
    COMMAND cargo build -p loom-duckdb --release --locked ${LOOM_DUCKDB_FEATURES}
            --target-dir "${LOOM_CARGO_TARGET_DIR}"
            --manifest-path "${WORKSPACE_CARGO_TOML}"
    WORKING_DIRECTORY "${WORKSPACE_ROOT}"
    COMMENT "Building libloom_duckdb.a (SQL adapter and shared runtime)"
)

# ---------------------------------------------------------------------------
# Step 2: The DuckDB extension shared library.
# The UDF lowering and the existing scan share one Rust static library.
# Includes: the DuckDB planner headers and both generated C headers.
# ---------------------------------------------------------------------------
add_library(loom_loadable_extension SHARED
    "${CMAKE_SOURCE_DIR}/loom_extension.cpp"
    "${CMAKE_SOURCE_DIR}/loom_sql.cpp"
    "${CMAKE_SOURCE_DIR}/loom_decode_sql.cpp"
    "${CMAKE_SOURCE_DIR}/audit/bound.cpp"
    "${CMAKE_SOURCE_DIR}/audit/session.cpp"
    "${CMAKE_SOURCE_DIR}/loom_udf.cpp"
    "${CMAKE_SOURCE_DIR}/loom_tensor.cpp"
    "${CMAKE_SOURCE_DIR}/loom_udf_sql.cpp"
    "${CMAKE_SOURCE_DIR}/loom_service.cpp"
)
option(LOOM_UDF_BENCHMARK "Register the native C++ benchmark controls" OFF)
if(LOOM_UDF_BENCHMARK)
    target_compile_definitions(loom_loadable_extension PRIVATE LOOM_UDF_BENCHMARK)
endif()

# The optional JIT lowers DecodeScan and L2S1 plans through the shared Rust
# backend. The C++ extension contains no native code emitter; libLLVM supplies
# the common ORC runtime used by the Rust static library.
if(LOOM_UDF_JIT)
    if(DEFINED ENV{LLVM_CONFIG})
        set(LOOM_LLVM_CONFIG "$ENV{LLVM_CONFIG}")
    else()
        find_program(LOOM_LLVM_CONFIG NAMES llvm-config-22 llvm-config llvm-config-21 llvm-config-20 REQUIRED)
    endif()
    if(APPLE AND LOOM_STATIC_ZSTD_DIR)
        # A relocatable macOS build links only the native JIT components.
        execute_process(COMMAND "${LOOM_LLVM_CONFIG}" --link-static --libfiles orcjit native asmparser
            OUTPUT_VARIABLE llvm_files OUTPUT_STRIP_TRAILING_WHITESPACE COMMAND_ERROR_IS_FATAL ANY)
        separate_arguments(llvm_library UNIX_COMMAND "${llvm_files}")
        list(APPEND llvm_library "${LOOM_STATIC_ZSTD_DIR}/libzstd.a" z)
        target_link_options(loom_loadable_extension PRIVATE "-Wl,-dead_strip" "-Wl,-dead_strip_dylibs")
    else()
        execute_process(COMMAND "${LOOM_LLVM_CONFIG}" --link-shared --libfiles
            OUTPUT_VARIABLE llvm_library OUTPUT_STRIP_TRAILING_WHITESPACE COMMAND_ERROR_IS_FATAL ANY)
        if(NOT EXISTS "${llvm_library}")
            message(FATAL_ERROR "LOOM_UDF_JIT requires the shared libLLVM library from llvm-config")
        endif()
    endif()
    target_sources(loom_loadable_extension PRIVATE
        loom_decode_jit.cpp
        loom_execution_provider.cpp
    )
    target_compile_definitions(loom_loadable_extension PRIVATE LOOM_UDF_JIT)
endif()

add_dependencies(loom_loadable_extension loom_duckdb_build)

target_include_directories(loom_loadable_extension PRIVATE
    "${duckdb_headers_SOURCE_DIR}/external/duckdb/src/include"
    "${CMAKE_SOURCE_DIR}/rust/include"
    "${WORKSPACE_ROOT}/crates/loom-ffi/include"
)

# Link the Rust decoder on both platforms.
target_link_libraries(loom_loadable_extension PRIVATE
    "${LIBLOOM_DUCKDB}"
    ${llvm_library}
)

# ---------------------------------------------------------------------------
# Step 3: Symbol resolution and hiding.
#
# macOS: -undefined dynamic_lookup lets DuckDB symbols resolve from the CLI at
#        runtime.  -exported_symbol restricts the export list to the named entry
#        symbol.
# Linux: the release CLI does not export DuckDB's C++ symbols. Resolve them
# inside the extension and keep the linked archives private.
# ---------------------------------------------------------------------------
if(APPLE)
    target_link_options(loom_loadable_extension PRIVATE
        "-undefined" "dynamic_lookup"
        "-Wl,-exported_symbol,_loom_duckdb_cpp_init"
    )
elseif(CMAKE_SYSTEM_NAME STREQUAL "Linux")
    if(CMAKE_SYSTEM_PROCESSOR MATCHES "^(x86_64|amd64|AMD64)$")
        set(DUCKDB_ARCH amd64)
        set(DUCKDB_SHA256 a2f17483390ed331bf7ef68e0568188b1ede28a112cc58561e49b6394198367e)
    elseif(CMAKE_SYSTEM_PROCESSOR MATCHES "^(aarch64|arm64)$")
        set(DUCKDB_ARCH arm64)
        set(DUCKDB_SHA256 b89b39dc12e3e6f21e598f53d9df987e36419fc0f3abf08d107689a1a4210bfb)
    else()
        message(FATAL_ERROR "Unsupported DuckDB Linux architecture: ${CMAKE_SYSTEM_PROCESSOR}")
    endif()

    FetchContent_Declare(duckdb_static_libs
        URL "https://github.com/duckdb/duckdb/releases/download/${DUCKDB_VERSION}/static-libs-linux-${DUCKDB_ARCH}.zip"
        URL_HASH "SHA256=${DUCKDB_SHA256}"
        TLS_VERIFY ON
    )
    FetchContent_MakeAvailable(duckdb_static_libs)
    find_package(Threads REQUIRED)
    # The release archives reference each other, including the generated
    # extension loader. Rescan until the linker has resolved all references.
    file(GLOB duckdb_archives "${duckdb_static_libs_SOURCE_DIR}/lib*.a")
    target_link_libraries(loom_loadable_extension PRIVATE
        "-Wl,--start-group" ${duckdb_archives} "-Wl,--end-group"
        Threads::Threads ${CMAKE_DL_LIBS}
    )
    # DuckDB's release archive defines static constexpr members such as
    # FileFlags::FILE_FLAGS_READ out of line. GCC's C++17 GNU_UNIQUE copies
    # conflict with those definitions in ld.bfd. Emit weak copies like Clang.
    target_compile_options(loom_loadable_extension PRIVATE
        "-fvisibility=hidden"
        "$<$<CXX_COMPILER_ID:GNU>:-fno-gnu-unique>"
    )
    target_link_options(loom_loadable_extension PRIVATE
        "-Wl,--exclude-libs,ALL" "-Wl,-z,defs" "-Wl,--gc-sections"
    )
endif()

# ---------------------------------------------------------------------------
# Step 4: Output naming.
# The file must be "loom.duckdb_extension" so that DuckDB dlsym's the entry
# symbol "loom_duckdb_cpp_init" (filebase = "loom").
# ---------------------------------------------------------------------------
set_target_properties(loom_loadable_extension PROPERTIES
    OUTPUT_NAME "loom"
    SUFFIX ".duckdb_extension"
    PREFIX ""
)

# ---------------------------------------------------------------------------
# Step 5: Platform detection for the footer stamp.
# ---------------------------------------------------------------------------
if(APPLE AND CMAKE_SYSTEM_PROCESSOR MATCHES "arm64")
    set(DUCKDB_PLATFORM "osx_arm64")
elseif(APPLE)
    set(DUCKDB_PLATFORM "osx_amd64")
elseif(CMAKE_SYSTEM_NAME STREQUAL "Linux")
    set(DUCKDB_PLATFORM "linux_${DUCKDB_ARCH}")
else()
    message(FATAL_ERROR "Unsupported platform for DuckDB extension: ${CMAKE_SYSTEM_NAME}/${CMAKE_SYSTEM_PROCESSOR}")
endif()

file(WRITE "${CMAKE_BINARY_DIR}/duckdb_platform_out" "${DUCKDB_PLATFORM}")

message(STATUS "DuckDB extension platform: ${DUCKDB_PLATFORM}")

# ---------------------------------------------------------------------------
# Step 6: Footer-stamp POST_BUILD (the unsigned-load enabler).
# ---------------------------------------------------------------------------
add_custom_command(
    TARGET loom_loadable_extension
    POST_BUILD
    COMMAND ${CMAKE_COMMAND}
        -DABI_TYPE=CPP
        -DEXTENSION=$<TARGET_FILE:loom_loadable_extension>
        -DPLATFORM_FILE=${CMAKE_BINARY_DIR}/duckdb_platform_out
        -DVERSION_FIELD=${DUCKDB_VERSION}
        -DEXTENSION_VERSION=""
        -DNULL_FILE=${CMAKE_SOURCE_DIR}/vendor/null.txt
        -P ${CMAKE_SOURCE_DIR}/vendor/append_metadata.cmake
    COMMENT "Stamping DuckDB extension footer (version=${DUCKDB_VERSION}, platform=${DUCKDB_PLATFORM}, abi=CPP)"
)
