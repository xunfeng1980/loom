#include <jni.h>

#include <stdint.h>
#include <stdio.h>

#include "loom_l2s1.h"
#include "loom_l2s1_carray.h"

static void throw_loom_message(JNIEnv *env, const char *message) {
    if ((*env)->ExceptionCheck(env)) {
        return;
    }

    jclass exception_class = (*env)->FindClass(env, "io/loom/spark/LoomException");
    if (exception_class != NULL) {
        (*env)->ThrowNew(env, exception_class, message);
        (*env)->DeleteLocalRef(env, exception_class);
    }
}

static void throw_loom_status(JNIEnv *env, const char *operation, int32_t status) {
    if ((*env)->ExceptionCheck(env)) {
        return;
    }

    const char *detail = loom_l2s1_last_error();
    char message[1024];
    if (detail != NULL && detail[0] != '\0') {
        snprintf(message, sizeof(message), "%s failed: %s", operation, detail);
    } else {
        snprintf(message, sizeof(message), "%s failed with status %d", operation, status);
    }
    throw_loom_message(env, message);
}

static void throw_loom_structured_status(
    JNIEnv *env,
    const char *operation,
    int32_t status,
    LoomL2S1SupportComponent component,
    bool unsupported,
    const LoomPublicationProgress *progress) {
    if ((*env)->ExceptionCheck(env)) {
        return;
    }
    LoomPublicationProgress empty = {0};
    if (progress == NULL) {
        progress = &empty;
    }
    jclass exception_class = (*env)->FindClass(env, "io/loom/spark/LoomException");
    if (exception_class == NULL) {
        return;
    }
    jmethodID constructor = (*env)->GetStaticMethodID(
        env,
        exception_class,
        "nativeError",
        "(Ljava/lang/String;Ljava/lang/String;IIZZJJJJZZ)Lio/loom/spark/LoomException;");
    if (constructor == NULL) {
        (*env)->DeleteLocalRef(env, exception_class);
        return;
    }
    jstring java_operation = (*env)->NewStringUTF(env, operation);
    const char *detail = loom_l2s1_last_error();
    jstring java_detail = detail == NULL ? NULL : (*env)->NewStringUTF(env, detail);
    if ((*env)->ExceptionCheck(env)) {
        (*env)->DeleteLocalRef(env, exception_class);
        return;
    }
    jobject exception = (*env)->CallStaticObjectMethod(
        env,
        exception_class,
        constructor,
        java_operation,
        java_detail,
        (jint)status,
        (jint)component,
        unsupported,
        progress != &empty,
        (jlong)progress->published_input_rows,
        (jlong)progress->published_output_rows,
        (jlong)progress->current_window_input_rows,
        (jlong)progress->current_window_output_rows,
        progress->current_window_input_known,
        progress->current_window_output_known);
    (*env)->DeleteLocalRef(env, java_operation);
    if (java_detail != NULL) {
        (*env)->DeleteLocalRef(env, java_detail);
    }
    (*env)->DeleteLocalRef(env, exception_class);
    if (exception != NULL && !(*env)->ExceptionCheck(env)) {
        (*env)->Throw(env, (jthrowable)exception);
        (*env)->DeleteLocalRef(env, exception);
    }
}

static void throw_loom_last_error(JNIEnv *env, const char *operation) {
    if ((*env)->ExceptionCheck(env)) {
        return;
    }

    const char *detail = loom_l2s1_last_error();
    char message[1024];
    if (detail != NULL && detail[0] != '\0') {
        snprintf(message, sizeof(message), "%s failed: %s", operation, detail);
    } else {
        snprintf(message, sizeof(message), "%s failed without a diagnostic", operation);
    }
    throw_loom_message(env, message);
}

static void throw_jni_failure(JNIEnv *env, const char *message) {
    if (!(*env)->ExceptionCheck(env)) {
        throw_loom_message(env, message);
    }
}

static int valid_range(JNIEnv *env, jlong capacity, jint offset, jint length) {
    if (offset < 0 || length < 0 || (jlong)offset > capacity ||
        (jlong)length > capacity - (jlong)offset) {
        throw_loom_message(env, "input offset and length are outside the supplied buffer");
        return 0;
    }
    return 1;
}

static int valid_limits(
    JNIEnv *env,
    jlong max_steps,
    jlong max_input_bytes,
    jlong max_output_cells,
    jlong max_output_bytes,
    jlong max_scratch_bytes) {
    if (max_steps < 0 || max_input_bytes < 0 || max_output_cells < 0 ||
        max_output_bytes < 0 || max_scratch_bytes < 0) {
        throw_loom_message(env, "run limits must be non-negative");
        return 0;
    }
    return 1;
}

static int valid_backend(JNIEnv *env, jint backend) {
    if (backend == LOOM_BACKEND_INTERP) {
        throw_loom_message(env, "Loom Interpreter was removed; backend must be JIT or AUTO");
        return 0;
    }
    if (backend != LOOM_BACKEND_JIT && backend != LOOM_BACKEND_AUTO) {
        throw_loom_message(env, "backend must be JIT or AUTO");
        return 0;
    }
    return 1;
}

static LoomRunLimits make_limits(
    jlong max_steps,
    jlong max_input_bytes,
    jlong max_output_cells,
    jlong max_output_bytes,
    jlong max_scratch_bytes) {
    LoomRunLimits limits = {
        (uint64_t)max_steps,
        (uint64_t)max_input_bytes,
        (uint64_t)max_output_cells,
        (uint64_t)max_output_bytes,
        (uint64_t)max_scratch_bytes,
    };
    return limits;
}

static const char *borrow_table(JNIEnv *env, jstring table) {
    if (table == NULL) {
        return NULL;
    }
    const char *table_chars = (*env)->GetStringUTFChars(env, table, NULL);
    if (table_chars == NULL) {
        throw_jni_failure(env, "could not access the table name");
    }
    return table_chars;
}

static int32_t execute_native_backend(
    JNIEnv *env,
    jlong raw_handle,
    jstring table,
    const uint8_t *input,
    size_t input_len,
    jint backend,
    jlong max_steps,
    jlong max_input_bytes,
    jlong max_output_cells,
    jlong max_output_bytes,
    jlong max_scratch_bytes,
    uint8_t **out_bytes,
    size_t *out_len) {
    if (raw_handle == 0) {
        throw_loom_message(env, "program handle is closed");
        return -1;
    }
    if (!valid_backend(env, backend) ||
        !valid_limits(
            env,
            max_steps,
            max_input_bytes,
            max_output_cells,
            max_output_bytes,
            max_scratch_bytes)) {
        return -1;
    }

    const char *table_chars = borrow_table(env, table);
    if (table != NULL && table_chars == NULL) {
        return -1;
    }
    LoomRunLimits limits = make_limits(
        max_steps,
        max_input_bytes,
        max_output_cells,
        max_output_bytes,
        max_scratch_bytes);
    int32_t status = loom_l2s1_run_backend(
        (const LoomL2S1Handle *)(intptr_t)raw_handle,
        table_chars,
        input,
        input_len,
        (LoomBackend)backend,
        &limits,
        out_bytes,
        out_len,
        NULL);
    if (table_chars != NULL) {
        (*env)->ReleaseStringUTFChars(env, table, table_chars);
    }
    return status;
}

static int32_t execute_native(
    JNIEnv *env,
    jlong raw_handle,
    jstring table,
    const uint8_t *input,
    size_t input_len,
    jlong max_steps,
    jlong max_input_bytes,
    jlong max_output_cells,
    jlong max_output_bytes,
    jlong max_scratch_bytes,
    uint8_t **out_bytes,
    size_t *out_len) {
    if (raw_handle == 0) {
        throw_loom_message(env, "program handle is closed");
        return -1;
    }
    if (!valid_limits(
            env,
            max_steps,
            max_input_bytes,
            max_output_cells,
            max_output_bytes,
            max_scratch_bytes)) {
        return -1;
    }

    const char *table_chars = borrow_table(env, table);
    if (table != NULL && table_chars == NULL) {
        return -1;
    }
    LoomRunLimits limits = make_limits(
        max_steps,
        max_input_bytes,
        max_output_cells,
        max_output_bytes,
        max_scratch_bytes);
    int32_t status = loom_l2s1_run(
        (const LoomL2S1Handle *)(intptr_t)raw_handle,
        table_chars,
        input,
        input_len,
        &limits,
        out_bytes,
        out_len);
    if (table_chars != NULL) {
        (*env)->ReleaseStringUTFChars(env, table, table_chars);
    }
    return status;
}

static int32_t execute_carray_native(
    JNIEnv *env,
    jlong raw_handle,
    jstring table,
    const uint8_t *input,
    size_t input_len,
    jint backend,
    jlong max_steps,
    jlong max_input_bytes,
    jlong max_output_cells,
    jlong max_output_bytes,
    jlong max_scratch_bytes,
    jlong array_address,
    jlong schema_address) {
    if (raw_handle == 0) {
        throw_loom_message(env, "program handle is closed");
        return -1;
    }
    if (array_address == 0 || schema_address == 0) {
        throw_loom_message(env, "Arrow C Data output addresses must be non-zero");
        return -1;
    }
    if (!valid_backend(env, backend) ||
        !valid_limits(
            env,
            max_steps,
            max_input_bytes,
            max_output_cells,
            max_output_bytes,
            max_scratch_bytes)) {
        return -1;
    }
    const char *table_chars = borrow_table(env, table);
    if (table != NULL && table_chars == NULL) {
        return -1;
    }
    LoomRunLimits limits = make_limits(
        max_steps,
        max_input_bytes,
        max_output_cells,
        max_output_bytes,
        max_scratch_bytes);
    int32_t status = loom_l2s1_run_carray_backend(
        (const LoomL2S1Handle *)(intptr_t)raw_handle,
        table_chars,
        input,
        input_len,
        (LoomBackend)backend,
        &limits,
        (struct ArrowArray *)(intptr_t)array_address,
        (struct ArrowSchema *)(intptr_t)schema_address,
        NULL);
    if (table_chars != NULL) {
        (*env)->ReleaseStringUTFChars(env, table, table_chars);
    }
    return status;
}

static jbyteArray copy_native_result(JNIEnv *env, uint8_t *out_bytes, size_t out_len) {
    if (out_bytes == NULL && out_len != 0) {
        throw_loom_message(env, "loom_l2s1_run returned null bytes with a nonzero length");
        return NULL;
    }
    if (out_len > (size_t)INT32_MAX) {
        if (out_bytes != NULL) {
            (void)loom_l2s1_free_bytes(out_bytes, out_len);
        }
        throw_loom_message(env, "Arrow IPC output exceeds the Java byte array size limit");
        return NULL;
    }

    jbyteArray result = (*env)->NewByteArray(env, (jsize)out_len);
    if (result == NULL) {
        if (out_bytes != NULL) {
            (void)loom_l2s1_free_bytes(out_bytes, out_len);
        }
        throw_jni_failure(env, "could not allocate the Arrow IPC result");
        return NULL;
    }

    if (out_len != 0) {
        (*env)->SetByteArrayRegion(env, result, 0, (jsize)out_len, (const jbyte *)out_bytes);
    }
    if (out_bytes != NULL) {
        int32_t free_status = loom_l2s1_free_bytes(out_bytes, out_len);
        if (free_status != 0 && !(*env)->ExceptionCheck(env)) {
            throw_loom_status(env, "loom_l2s1_free_bytes", free_status);
            (*env)->DeleteLocalRef(env, result);
            return NULL;
        }
    }
    if ((*env)->ExceptionCheck(env)) {
        (*env)->DeleteLocalRef(env, result);
        return NULL;
    }
    return result;
}

JNIEXPORT jint JNICALL Java_io_loom_spark_NativeProgram_nativeAbiVersion(
    JNIEnv *env, jclass program_class) {
    (void)env;
    (void)program_class;
    return (jint)loom_l2s1_abi_version();
}

JNIEXPORT jlong JNICALL Java_io_loom_spark_NativeProgram_nativeLoad(
    JNIEnv *env, jclass program_class, jbyteArray plan) {
    (void)program_class;
    if (plan == NULL) {
        throw_loom_message(env, "plan must not be null");
        return 0;
    }

    jsize plan_len = (*env)->GetArrayLength(env, plan);
    jbyte *plan_bytes = (*env)->GetByteArrayElements(env, plan, NULL);
    if (plan_bytes == NULL) {
        throw_jni_failure(env, "could not access plan bytes");
        return 0;
    }

    LoomL2S1Handle *handle = loom_l2s1_load(
        (const uint8_t *)plan_bytes, (size_t)plan_len);
    (*env)->ReleaseByteArrayElements(env, plan, plan_bytes, JNI_ABORT);

    if (handle == NULL) {
        throw_loom_last_error(env, "loom_l2s1_load");
        return 0;
    }
    return (jlong)(intptr_t)handle;
}

JNIEXPORT jint JNICALL Java_io_loom_spark_NativeProgram_nativePreflight(
    JNIEnv *env,
    jclass program_class,
    jlong raw_handle,
    jstring table,
    jint backend) {
    (void)program_class;
    if (raw_handle == 0) {
        throw_loom_message(env, "program handle is closed");
        return LOOM_BACKEND_AUTO;
    }
    if (!valid_backend(env, backend)) {
        return LOOM_BACKEND_AUTO;
    }
    const char *table_chars = borrow_table(env, table);
    if (table != NULL && table_chars == NULL) {
        return LOOM_BACKEND_AUTO;
    }
    LoomL2S1SupportResult support = {0};
    int32_t status = loom_l2s1_support(
        (const LoomL2S1Handle *)(intptr_t)raw_handle,
        table_chars,
        (LoomBackend)backend,
        &support);
    LoomBackend selected = support.backend;
    if (table_chars != NULL) {
        (*env)->ReleaseStringUTFChars(env, table, table_chars);
    }
    if (status != 0) {
        throw_loom_structured_status(
            env, "loom_l2s1_support", status, support.limitation,
            status == LOOM_L2S1_RUN_ERROR && support.status == LOOM_L2S1_SUPPORT_UNSUPPORTED, NULL);
        return LOOM_BACKEND_AUTO;
    }
    if (support.status != LOOM_L2S1_SUPPORT_SUPPORTED || selected != LOOM_BACKEND_JIT) {
        throw_loom_message(env, "Loom automatic backend selection did not resolve to JIT");
        return LOOM_BACKEND_AUTO;
    }
    return (jint)selected;
}

JNIEXPORT jbyteArray JNICALL Java_io_loom_spark_NativeProgram_nativeRun(
    JNIEnv *env,
    jclass program_class,
    jlong raw_handle,
    jstring table,
    jbyteArray input,
    jint offset,
    jint length,
    jlong max_steps,
    jlong max_input_bytes,
    jlong max_output_cells,
    jlong max_output_bytes,
    jlong max_scratch_bytes) {
    (void)program_class;
    if (input == NULL) {
        throw_loom_message(env, "input must not be null");
        return NULL;
    }
    jsize capacity = (*env)->GetArrayLength(env, input);
    if (!valid_range(env, capacity, offset, length)) {
        return NULL;
    }

    jbyte *input_bytes = (*env)->GetByteArrayElements(env, input, NULL);
    if (input_bytes == NULL) {
        throw_jni_failure(env, "could not access input bytes");
        return NULL;
    }

    uint8_t *out_bytes = NULL;
    size_t out_len = 0;
    int32_t status = execute_native(
        env,
        raw_handle,
        table,
        length == 0 ? NULL : (const uint8_t *)input_bytes + offset,
        (size_t)length,
        max_steps,
        max_input_bytes,
        max_output_cells,
        max_output_bytes,
        max_scratch_bytes,
        &out_bytes,
        &out_len);
    (*env)->ReleaseByteArrayElements(env, input, input_bytes, JNI_ABORT);

    if (status != 0) {
        throw_loom_status(env, "loom_l2s1_run", status);
        return NULL;
    }
    return copy_native_result(env, out_bytes, out_len);
}

JNIEXPORT jbyteArray JNICALL Java_io_loom_spark_NativeProgram_nativeRunDirect(
    JNIEnv *env,
    jclass program_class,
    jlong raw_handle,
    jstring table,
    jobject input,
    jint position,
    jint length,
    jlong max_steps,
    jlong max_input_bytes,
    jlong max_output_cells,
    jlong max_output_bytes,
    jlong max_scratch_bytes) {
    (void)program_class;
    if (input == NULL) {
        throw_loom_message(env, "input must not be null");
        return NULL;
    }
    jlong capacity = (*env)->GetDirectBufferCapacity(env, input);
    if (capacity < 0) {
        throw_loom_message(env, "input must be a direct ByteBuffer");
        return NULL;
    }
    if (!valid_range(env, capacity, position, length)) {
        return NULL;
    }
    const uint8_t *input_bytes = (const uint8_t *)(*env)->GetDirectBufferAddress(env, input);
    if (input_bytes == NULL && length != 0) {
        throw_loom_message(env, "could not access direct input bytes");
        return NULL;
    }
    if (length == 0) {
        input_bytes = NULL;
    } else {
        input_bytes += position;
    }

    uint8_t *out_bytes = NULL;
    size_t out_len = 0;
    int32_t status = execute_native(
        env,
        raw_handle,
        table,
        input_bytes,
        (size_t)length,
        max_steps,
        max_input_bytes,
        max_output_cells,
        max_output_bytes,
        max_scratch_bytes,
        &out_bytes,
        &out_len);
    if (status != 0) {
        throw_loom_status(env, "loom_l2s1_run", status);
        return NULL;
    }
    return copy_native_result(env, out_bytes, out_len);
}

JNIEXPORT jbyteArray JNICALL Java_io_loom_spark_NativeProgram_nativeRunBackend(
    JNIEnv *env,
    jclass program_class,
    jlong raw_handle,
    jstring table,
    jbyteArray input,
    jint offset,
    jint length,
    jint backend,
    jlong max_steps,
    jlong max_input_bytes,
    jlong max_output_cells,
    jlong max_output_bytes,
    jlong max_scratch_bytes) {
    (void)program_class;
    if (input == NULL) {
        throw_loom_message(env, "input must not be null");
        return NULL;
    }
    jsize capacity = (*env)->GetArrayLength(env, input);
    if (!valid_range(env, capacity, offset, length)) {
        return NULL;
    }
    jbyte *input_bytes = (*env)->GetByteArrayElements(env, input, NULL);
    if (input_bytes == NULL) {
        throw_jni_failure(env, "could not access input bytes");
        return NULL;
    }
    uint8_t *out_bytes = NULL;
    size_t out_len = 0;
    int32_t status = execute_native_backend(
        env,
        raw_handle,
        table,
        length == 0 ? NULL : (const uint8_t *)input_bytes + offset,
        (size_t)length,
        backend,
        max_steps,
        max_input_bytes,
        max_output_cells,
        max_output_bytes,
        max_scratch_bytes,
        &out_bytes,
        &out_len);
    (*env)->ReleaseByteArrayElements(env, input, input_bytes, JNI_ABORT);
    if (status != 0) {
        throw_loom_status(env, "loom_l2s1_run_backend", status);
        return NULL;
    }
    return copy_native_result(env, out_bytes, out_len);
}

JNIEXPORT jbyteArray JNICALL Java_io_loom_spark_NativeProgram_nativeRunBackendDirect(
    JNIEnv *env,
    jclass program_class,
    jlong raw_handle,
    jstring table,
    jobject input,
    jint position,
    jint length,
    jint backend,
    jlong max_steps,
    jlong max_input_bytes,
    jlong max_output_cells,
    jlong max_output_bytes,
    jlong max_scratch_bytes) {
    (void)program_class;
    if (input == NULL) {
        throw_loom_message(env, "input must not be null");
        return NULL;
    }
    jlong capacity = (*env)->GetDirectBufferCapacity(env, input);
    if (capacity < 0) {
        throw_loom_message(env, "input must be a direct ByteBuffer");
        return NULL;
    }
    if (!valid_range(env, capacity, position, length)) {
        return NULL;
    }
    const uint8_t *input_bytes = (const uint8_t *)(*env)->GetDirectBufferAddress(env, input);
    if (input_bytes == NULL && length != 0) {
        throw_loom_message(env, "could not access direct input bytes");
        return NULL;
    }
    input_bytes = length == 0 ? NULL : input_bytes + position;
    uint8_t *out_bytes = NULL;
    size_t out_len = 0;
    int32_t status = execute_native_backend(
        env,
        raw_handle,
        table,
        input_bytes,
        (size_t)length,
        backend,
        max_steps,
        max_input_bytes,
        max_output_cells,
        max_output_bytes,
        max_scratch_bytes,
        &out_bytes,
        &out_len);
    if (status != 0) {
        throw_loom_status(env, "loom_l2s1_run_backend", status);
        return NULL;
    }
    return copy_native_result(env, out_bytes, out_len);
}

JNIEXPORT void JNICALL Java_io_loom_spark_NativeProgram_nativeRunCArray(
    JNIEnv *env,
    jclass program_class,
    jlong raw_handle,
    jstring table,
    jbyteArray input,
    jint offset,
    jint length,
    jint backend,
    jlong max_steps,
    jlong max_input_bytes,
    jlong max_output_cells,
    jlong max_output_bytes,
    jlong max_scratch_bytes,
    jlong array_address,
    jlong schema_address) {
    (void)program_class;
    if (input == NULL) {
        throw_loom_message(env, "input must not be null");
        return;
    }
    jsize capacity = (*env)->GetArrayLength(env, input);
    if (!valid_range(env, capacity, offset, length)) {
        return;
    }
    jbyte *input_bytes = (*env)->GetByteArrayElements(env, input, NULL);
    if (input_bytes == NULL) {
        throw_jni_failure(env, "could not access input bytes");
        return;
    }
    int32_t status = execute_carray_native(
        env,
        raw_handle,
        table,
        length == 0 ? NULL : (const uint8_t *)input_bytes + offset,
        (size_t)length,
        backend,
        max_steps,
        max_input_bytes,
        max_output_cells,
        max_output_bytes,
        max_scratch_bytes,
        array_address,
        schema_address);
    (*env)->ReleaseByteArrayElements(env, input, input_bytes, JNI_ABORT);
    if (status != 0) {
        throw_loom_status(env, "loom_l2s1_run_carray", status);
    }
}

JNIEXPORT void JNICALL Java_io_loom_spark_NativeProgram_nativeRunCArrayDirect(
    JNIEnv *env,
    jclass program_class,
    jlong raw_handle,
    jstring table,
    jobject input,
    jint position,
    jint length,
    jint backend,
    jlong max_steps,
    jlong max_input_bytes,
    jlong max_output_cells,
    jlong max_output_bytes,
    jlong max_scratch_bytes,
    jlong array_address,
    jlong schema_address) {
    (void)program_class;
    if (input == NULL) {
        throw_loom_message(env, "input must not be null");
        return;
    }
    jlong capacity = (*env)->GetDirectBufferCapacity(env, input);
    if (capacity < 0) {
        throw_loom_message(env, "input must be a direct ByteBuffer");
        return;
    }
    if (!valid_range(env, capacity, position, length)) {
        return;
    }
    const uint8_t *input_bytes = (const uint8_t *)(*env)->GetDirectBufferAddress(env, input);
    if (input_bytes == NULL && length != 0) {
        throw_loom_message(env, "could not access direct input bytes");
        return;
    }
    input_bytes = length == 0 ? NULL : input_bytes + position;
    int32_t status = execute_carray_native(
        env,
        raw_handle,
        table,
        input_bytes,
        (size_t)length,
        backend,
        max_steps,
        max_input_bytes,
        max_output_cells,
        max_output_bytes,
        max_scratch_bytes,
        array_address,
        schema_address);
    if (status != 0) {
        throw_loom_status(env, "loom_l2s1_run_carray", status);
    }
}

JNIEXPORT void JNICALL Java_io_loom_spark_NativeProgram_nativeClose(
    JNIEnv *env, jclass program_class, jlong raw_handle) {
    (void)env;
    (void)program_class;
    if (raw_handle != 0) {
        loom_l2s1_close((LoomL2S1Handle *)(intptr_t)raw_handle);
    }
}


typedef struct JavaStreamEvents {
    JNIEnv *env;
    jobject events;
    jmethodID add;
    jmethodID create_event;
    jclass event_class;
} JavaStreamEvents;

static int init_java_stream_events(JNIEnv *env, JavaStreamEvents *context) {
    context->env = env;
    context->events = NULL;
    context->add = NULL;
    context->create_event = NULL;
    context->event_class = NULL;

    jclass list_class = (*env)->FindClass(env, "java/util/ArrayList");
    if (list_class == NULL) {
        return 0;
    }
    jmethodID constructor = (*env)->GetMethodID(env, list_class, "<init>", "()V");
    context->add = (*env)->GetMethodID(
        env, list_class, "add", "(Ljava/lang/Object;)Z");
    if (constructor != NULL) {
        context->events = (*env)->NewObject(env, list_class, constructor);
    }
    (*env)->DeleteLocalRef(env, list_class);

    jclass event_class = (*env)->FindClass(env, "io/loom/spark/NativeStream");
    if (event_class != NULL) {
        context->create_event = (*env)->GetStaticMethodID(
            env,
            event_class,
            "createEvent",
            "(II[BJJJJJ)Lio/loom/spark/NativeStream$Event;");
    }
    context->event_class = event_class;
    return !(*env)->ExceptionCheck(env) && context->events != NULL &&
           context->add != NULL && context->create_event != NULL;
}

static int32_t collect_java_stream_event(void *raw_context, const LoomStreamEvent *event) {
    JavaStreamEvents *context = (JavaStreamEvents *)raw_context;
    JNIEnv *env = context->env;
    if (event == NULL || (*env)->ExceptionCheck(env)) {
        return 1;
    }
    if (event->ipc_len > (size_t)INT32_MAX ||
        (event->ipc_bytes == NULL && event->ipc_len != 0)) {
        throw_loom_message(env, "invalid native stream IPC extent");
        return 1;
    }

    jbyteArray ipc = NULL;
    if (event->kind == LOOM_STREAM_WINDOW) {
        ipc = (*env)->NewByteArray(env, (jsize)event->ipc_len);
        if (ipc == NULL) {
            return 1;
        }
        if (event->ipc_len != 0) {
            (*env)->SetByteArrayRegion(
                env, ipc, 0, (jsize)event->ipc_len, (const jbyte *)event->ipc_bytes);
        }
    }
    if ((*env)->ExceptionCheck(env)) {
        if (ipc != NULL) {
            (*env)->DeleteLocalRef(env, ipc);
        }
        return 1;
    }

    jobject java_event = (*env)->CallStaticObjectMethod(
        env,
        context->event_class,
        context->create_event,
        (jint)event->kind,
        (jint)event->backend,
        ipc,
        (jlong)event->window_id,
        (jlong)event->first,
        (jlong)event->last,
        (jlong)event->window_count,
        (jlong)event->source_rows);
    if (ipc != NULL) {
        (*env)->DeleteLocalRef(env, ipc);
    }
    if (java_event == NULL || (*env)->ExceptionCheck(env)) {
        return 1;
    }
    (*env)->CallBooleanMethod(env, context->events, context->add, java_event);
    (*env)->DeleteLocalRef(env, java_event);
    return (*env)->ExceptionCheck(env) ? 1 : LOOM_L2S1_OK;
}

static jobject finish_java_stream_call(
    JNIEnv *env,
    JavaStreamEvents *context,
    int32_t status,
    const char *operation,
    const LoomPublicationProgress *progress) {
    if (status != 0) {
        throw_loom_structured_status(env, operation, status, LOOM_L2S1_SUPPORT_NONE, false, progress);
    }
    (*env)->DeleteLocalRef(env, context->event_class);
    if (status != 0 || (*env)->ExceptionCheck(env)) {
        (*env)->DeleteLocalRef(env, context->events);
        return NULL;
    }
    return context->events;
}

JNIEXPORT jlong JNICALL Java_io_loom_spark_NativeStream_nativeStreamOpen(
    JNIEnv *env,
    jclass stream_class,
    jlong raw_program,
    jstring table,
    jlong max_steps,
    jlong max_input_bytes,
    jlong max_output_cells,
    jlong max_output_bytes,
    jlong max_scratch_bytes,
    jlong chunk_bytes,
    jlong max_record_bytes,
    jlong stream_max_input_bytes,
    jlong window_rows,
    jint backend) {
    (void)stream_class;
    if (raw_program == 0) {
        throw_loom_message(env, "program handle is closed");
        return 0;
    }
    if (!valid_backend(env, backend) ||
        !valid_limits(
            env,
            max_steps,
            max_input_bytes,
            max_output_cells,
            max_output_bytes,
            max_scratch_bytes)) {
        return 0;
    }
    if (chunk_bytes <= 0 || max_record_bytes <= 0 || stream_max_input_bytes <= 0 ||
        window_rows < 0) {
        throw_loom_message(env, "stream options are outside their valid ranges");
        return 0;
    }
    const char *table_chars = borrow_table(env, table);
    if (table != NULL && table_chars == NULL) {
        return 0;
    }
    LoomRunLimits limits = make_limits(
        max_steps,
        max_input_bytes,
        max_output_cells,
        max_output_bytes,
        max_scratch_bytes);
    LoomStreamOptions options = {
        (uint64_t)chunk_bytes,
        (uint64_t)max_record_bytes,
        (uint64_t)stream_max_input_bytes,
        (uint64_t)window_rows,
    };
    LoomL2S1StreamHandle *stream = NULL;
    int32_t status = loom_l2s1_stream_open(
        (const LoomL2S1Handle *)(intptr_t)raw_program,
        table_chars,
        &limits,
        &options,
        (LoomBackend)backend,
        &stream);
    if (table_chars != NULL) {
        (*env)->ReleaseStringUTFChars(env, table, table_chars);
    }
    if (status != 0) {
        throw_loom_status(env, "loom_l2s1_stream_open", status);
        return 0;
    }
    if (stream == NULL) {
        throw_loom_message(env, "loom_l2s1_stream_open returned a null handle");
        return 0;
    }
    return (jlong)(intptr_t)stream;
}

JNIEXPORT jobject JNICALL Java_io_loom_spark_NativeStream_nativeStreamPush(
    JNIEnv *env,
    jclass stream_class,
    jlong raw_handle,
    jbyteArray input,
    jint offset,
    jint length) {
    (void)stream_class;
    if (raw_handle == 0) {
        throw_loom_message(env, "stream handle is closed");
        return NULL;
    }
    if (input == NULL) {
        throw_loom_message(env, "input must not be null");
        return NULL;
    }
    jsize capacity = (*env)->GetArrayLength(env, input);
    if (!valid_range(env, capacity, offset, length)) {
        return NULL;
    }
    JavaStreamEvents context;
    if (!init_java_stream_events(env, &context)) {
        throw_jni_failure(env, "could not create the stream event list");
        return NULL;
    }
    jbyte *input_bytes = (*env)->GetByteArrayElements(env, input, NULL);
    if (input_bytes == NULL) {
        (*env)->DeleteLocalRef(env, context.events);
        throw_jni_failure(env, "could not access input bytes");
        return NULL;
    }
    LoomPublicationProgress progress = {0};
    int32_t status = loom_l2s1_stream_push_progress(
        (const LoomL2S1StreamHandle *)(intptr_t)raw_handle,
        length == 0 ? NULL : (const uint8_t *)input_bytes + offset,
        (size_t)length,
        collect_java_stream_event,
        &context,
        &progress);
    (*env)->ReleaseByteArrayElements(env, input, input_bytes, JNI_ABORT);
    return finish_java_stream_call(env, &context, status, "loom_l2s1_stream_push", &progress);
}

JNIEXPORT jobject JNICALL Java_io_loom_spark_NativeStream_nativeStreamPushDirect(
    JNIEnv *env,
    jclass stream_class,
    jlong raw_handle,
    jobject input,
    jint position,
    jint length) {
    (void)stream_class;
    if (raw_handle == 0) {
        throw_loom_message(env, "stream handle is closed");
        return NULL;
    }
    if (input == NULL) {
        throw_loom_message(env, "input must not be null");
        return NULL;
    }
    jlong capacity = (*env)->GetDirectBufferCapacity(env, input);
    if (capacity < 0) {
        throw_loom_message(env, "input must be a direct ByteBuffer");
        return NULL;
    }
    if (!valid_range(env, capacity, position, length)) {
        return NULL;
    }
    const uint8_t *input_bytes = (const uint8_t *)(*env)->GetDirectBufferAddress(env, input);
    if (input_bytes == NULL && length != 0) {
        throw_loom_message(env, "could not access direct input bytes");
        return NULL;
    }
    input_bytes = length == 0 ? NULL : input_bytes + position;
    JavaStreamEvents context;
    if (!init_java_stream_events(env, &context)) {
        throw_jni_failure(env, "could not create the stream event list");
        return NULL;
    }
    LoomPublicationProgress progress = {0};
    int32_t status = loom_l2s1_stream_push_progress(
        (const LoomL2S1StreamHandle *)(intptr_t)raw_handle,
        input_bytes,
        (size_t)length,
        collect_java_stream_event,
        &context,
        &progress);
    return finish_java_stream_call(env, &context, status, "loom_l2s1_stream_push", &progress);
}

JNIEXPORT jobject JNICALL Java_io_loom_spark_NativeStream_nativeStreamFinish(
    JNIEnv *env, jclass stream_class, jlong raw_handle) {
    (void)stream_class;
    if (raw_handle == 0) {
        throw_loom_message(env, "stream handle is closed");
        return NULL;
    }
    JavaStreamEvents context;
    if (!init_java_stream_events(env, &context)) {
        loom_l2s1_stream_close((LoomL2S1StreamHandle *)(intptr_t)raw_handle);
        throw_jni_failure(env, "could not create the stream event list");
        return NULL;
    }
    LoomPublicationProgress progress = {0};
    int32_t status = loom_l2s1_stream_finish_progress(
        (LoomL2S1StreamHandle *)(intptr_t)raw_handle,
        collect_java_stream_event,
        &context,
        &progress);
    return finish_java_stream_call(env, &context, status, "loom_l2s1_stream_finish", &progress);
}

JNIEXPORT void JNICALL Java_io_loom_spark_NativeStream_nativeStreamClose(
    JNIEnv *env, jclass stream_class, jlong raw_handle) {
    (void)env;
    (void)stream_class;
    if (raw_handle != 0) {
        loom_l2s1_stream_close((LoomL2S1StreamHandle *)(intptr_t)raw_handle);
    }
}
