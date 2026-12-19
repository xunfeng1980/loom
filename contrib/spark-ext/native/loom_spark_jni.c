#include <jni.h>

#include <stdint.h>
#include <stdio.h>

#include "loom_l2s1.h"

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

    const char *table_chars = NULL;
    if (table != NULL) {
        table_chars = (*env)->GetStringUTFChars(env, table, NULL);
        if (table_chars == NULL) {
            throw_jni_failure(env, "could not access the table name");
            return -1;
        }
    }

    LoomRunLimits limits = {
        (uint64_t)max_steps,
        (uint64_t)max_input_bytes,
        (uint64_t)max_output_cells,
        (uint64_t)max_output_bytes,
        (uint64_t)max_scratch_bytes,
    };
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

JNIEXPORT void JNICALL Java_io_loom_spark_NativeProgram_nativeClose(
    JNIEnv *env, jclass program_class, jlong raw_handle) {
    (void)env;
    (void)program_class;
    if (raw_handle != 0) {
        loom_l2s1_close((LoomL2S1Handle *)(intptr_t)raw_handle);
    }
}
