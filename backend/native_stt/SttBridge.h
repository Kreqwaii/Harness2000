#pragma once

#include <stddef.h>
#include <stdint.h>
#include <stdbool.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct SttStatusInfo
{
    bool available;
    bool modelLoaded;
    bool recording;
    uint64_t recordingMs;
} SttStatusInfo;

typedef struct SttTranscribeOutput
{
    uint64_t durationMs;
    float rms;
} SttTranscribeOutput;

bool SttInitialize(
    const wchar_t* whisperDllPath,
    const wchar_t* modelPath,
    const wchar_t* wavDumpDir,
    bool useGpu,
    char* errBuf,
    size_t errCap);

void SttShutdown(void);

void SttGetStatus(
    SttStatusInfo* outStatus,
    char* errBuf,
    size_t errCap);

bool SttStartRecording(
    char* errBuf,
    size_t errCap);

bool SttStopAndTranscribe(
    char* outText,
    size_t outTextCap,
    SttTranscribeOutput* outMetrics,
    char* errBuf,
    size_t errCap);

bool SttStopAndTakeSamples(
    float** outSamples,
    size_t* outCount,
    char* errBuf,
    size_t errCap);

void SttFreeSamples(float* samples);

bool SttCancelRecording(
    char* errBuf,
    size_t errCap);

bool SttTranscribeSamples(
    const float* samples,
    size_t sampleCount,
    char* outText,
    size_t outTextCap,
    SttTranscribeOutput* outMetrics,
    char* errBuf,
    size_t errCap);

float SttComputeRms(
    const float* samples,
    size_t sampleCount);

void SttCleanAndFilterTranscript(
    const char* rawUtf8,
    char* outText,
    size_t outTextCap);

#ifdef __cplusplus
}
#endif
