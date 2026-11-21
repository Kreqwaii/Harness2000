#include "SttBridge.h"
#include "whisper.h"

#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#include <mmdeviceapi.h>
#include <audioclient.h>
#include <ks.h>
#include <ksmedia.h>

#include <algorithm>
#include <atomic>
#include <cctype>
#include <chrono>
#include <cmath>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <mutex>
#include <sstream>
#include <string>
#include <thread>
#include <vector>

namespace SttConstants
{
    constexpr uint32_t TARGET_SAMPLE_RATE = 16000;
    constexpr uint32_t MAX_RECORDING_SECONDS = 900;
    constexpr size_t INITIAL_AUDIO_BUFFER_SAMPLES = TARGET_SAMPLE_RATE * 60;
    constexpr float MIN_SPEECH_RMS_THRESHOLD = 0.0045f;
    constexpr size_t MIN_VALID_AUDIO_SAMPLES = TARGET_SAMPLE_RATE / 5;
    constexpr size_t TRAILING_SILENCE_PAD_SAMPLES = TARGET_SAMPLE_RATE / 4;
    constexpr DWORD DEVICE_READY_WAIT_TIMEOUT_MS = 5000;
    constexpr DWORD CAPTURE_POLL_INTERVAL_MS = 8;
    constexpr REFERENCE_TIME WASAPI_BUFFER_DURATION = 500000;
    constexpr int MIN_WHISPER_THREADS = 2;
    constexpr int MAX_WHISPER_THREADS = 6;
    constexpr float WHISPER_NO_SPEECH_THOLD = 0.6f;
    constexpr float WHISPER_LOGPROB_THOLD = -1.0f;
    constexpr size_t WAV_HEADER_BYTES = 44;
    constexpr float PCM16_SCALE_OUT = 32767.0f;
    constexpr float PCM16_SCALE_IN = 32768.0f;

    constexpr const char* WHISPER_MULTILINGUAL_PROMPT =
        "Привет! Здесь русская речь и English words: hello, okay, nice, bro, gaming, "
        "stack, background, Windows, C++, GPU, CUDA, API, memory, thread, callback, "
        "hook, build, release, debug, Discord, GitHub, Gemini, Argon, Flash.";
}

namespace
{
    constexpr CLSID CLSID_MMDeviceEnumerator_Local = __uuidof(MMDeviceEnumerator);
    constexpr IID IID_IMMDeviceEnumerator_Local = __uuidof(IMMDeviceEnumerator);
    constexpr IID IID_IAudioClient_Local = __uuidof(IAudioClient);
    constexpr IID IID_IAudioCaptureClient_Local = __uuidof(IAudioCaptureClient);

    using FnWhisperLogSet = void (*)(ggml_log_callback, void*);
    using FnWhisperContextDefaultParams = struct whisper_context_params (*)(void);
    using FnWhisperInitFromFileWithParams = struct whisper_context* (*)(const char*, struct whisper_context_params);
    using FnWhisperFree = void (*)(struct whisper_context*);
    using FnWhisperFullDefaultParams = struct whisper_full_params (*)(enum whisper_sampling_strategy);
    using FnWhisperFull = int (*)(struct whisper_context*, struct whisper_full_params, const float*, int);
    using FnWhisperFullNSegments = int (*)(struct whisper_context*);
    using FnWhisperFullGetSegmentText = const char* (*)(struct whisper_context*, int);
    using FnGgmlSetAbortCallback = ggml_abort_callback_t (*)(ggml_abort_callback_t);

    struct WhisperDynamicApi
    {
        HMODULE moduleHandle{ nullptr };
        FnWhisperLogSet logSet{ nullptr };
        FnWhisperContextDefaultParams contextDefaultParams{ nullptr };
        FnWhisperInitFromFileWithParams initFromFileWithParams{ nullptr };
        FnWhisperFree freeContext{ nullptr };
        FnWhisperFullDefaultParams fullDefaultParams{ nullptr };
        FnWhisperFull full{ nullptr };
        FnWhisperFullNSegments fullNSegments{ nullptr };
        FnWhisperFullGetSegmentText fullGetSegmentText{ nullptr };
    };

    void CopyToCBuffer(const std::string& src, char* dst, size_t cap)
    {
        if (!dst || cap == 0)
        {
            return;
        }
        size_t copyLen = std::min(src.size(), cap - 1);
        if (copyLen > 0)
        {
            std::memcpy(dst, src.data(), copyLen);
        }
        dst[copyLen] = '\0';
    }

    std::string WideToUtf8(const std::wstring& wideStr)
    {
        if (wideStr.empty())
        {
            return {};
        }

        int len = WideCharToMultiByte(
            CP_UTF8,
            0,
            wideStr.data(),
            static_cast<int>(wideStr.size()),
            nullptr,
            0,
            nullptr,
            nullptr);
        if (len <= 0)
        {
            return {};
        }

        std::string utf8(static_cast<size_t>(len), '\0');
        WideCharToMultiByte(
            CP_UTF8,
            0,
            wideStr.data(),
            static_cast<int>(wideStr.size()),
            utf8.data(),
            len,
            nullptr,
            nullptr);
        return utf8;
    }

    std::string ToLowerUtf8(const std::string& input)
    {
        std::string out = input;
        for (size_t i = 0; i < out.size(); ++i)
        {
            unsigned char c = static_cast<unsigned char>(out[i]);
            if (c < 128)
            {
                out[i] = static_cast<char>(std::tolower(c));
            }
            else if (c == 0xD0 && i + 1 < out.size())
            {
                unsigned char next = static_cast<unsigned char>(out[i + 1]);
                if (next >= 0x90 && next <= 0x9F)
                {
                    out[i + 1] = static_cast<char>(next + 0x20);
                    ++i;
                }
                else if (next >= 0xA0 && next <= 0xAF)
                {
                    out[i] = static_cast<char>(0xD1);
                    out[i + 1] = static_cast<char>(next - 0x20);
                    ++i;
                }
                else if (next == 0x81)
                {
                    out[i] = static_cast<char>(0xD1);
                    out[i + 1] = static_cast<char>(0x91);
                    ++i;
                }
            }
        }
        return out;
    }

    std::string TrimAndCleanTranscript(const std::string& rawText)
    {
        size_t start = rawText.find_first_not_of(" \t\r\n");
        if (start == std::string::npos)
        {
            return {};
        }

        size_t end = rawText.find_last_not_of(" \t\r\n");
        std::string trimmed = rawText.substr(start, end - start + 1);

        if ((trimmed.front() == '[' && trimmed.back() == ']') ||
            (trimmed.front() == '(' && trimmed.back() == ')') ||
            (trimmed.front() == '*' && trimmed.back() == '*'))
        {
            return {};
        }

        std::string cleaned;
        cleaned.reserve(trimmed.size());
        bool lastWasSpace = false;

        for (char ch : trimmed)
        {
            if (ch == ' ' || ch == '\r' || ch == '\n' || ch == '\t')
            {
                if (!lastWasSpace)
                {
                    cleaned.push_back(' ');
                    lastWasSpace = true;
                }
            }
            else
            {
                cleaned.push_back(ch);
                lastWasSpace = false;
            }
        }

        return cleaned;
    }

    std::string StripTrailingHallucinationSuffixes(const std::string& text)
    {
        std::string result = text;
        static const char* const kTrailingSuffixes[] = {
            "Продолжение следует...",
            "Продолжение следует.",
            "Продолжение следует",
            "Субтитры сделал DimaTorzok",
            "Субтитры создавал DimaTorzok",
            "Редактор субтитров"
        };

        for (const char* suffix : kTrailingSuffixes)
        {
            size_t pos = result.rfind(suffix);
            if (pos != std::string::npos && pos > 0 && (pos + std::strlen(suffix) + 4 >= result.size()))
            {
                result = TrimAndCleanTranscript(result.substr(0, pos));
            }
        }

        return result;
    }

    bool IsHallucinationPhrase(const std::string& text)
    {
        std::string cleaned = TrimAndCleanTranscript(text);
        if (cleaned.empty())
        {
            return true;
        }

        std::string lower = ToLowerUtf8(cleaned);
        static const char* const kKnownHallucinations[] = {
            "субтитры сделал",
            "субтитры создавал",
            "редактор субтитров",
            "dimatorzok",
            "dima torzok",
            "amara.org",
            "thank you for watching",
            "thanks for watching",
            "napisy stworzone przez",
            "podpis stworzony przez",
            "продолжение следует"
        };

        for (const char* phrase : kKnownHallucinations)
        {
            if (lower.find(phrase) != std::string::npos)
            {
                return true;
            }
        }

        return false;
    }

    std::string PostProcessTranscript(const std::string& rawText)
    {
        std::string cleaned = TrimAndCleanTranscript(rawText);
        cleaned = StripTrailingHallucinationSuffixes(cleaned);
        if (IsHallucinationPhrase(cleaned))
        {
            return {};
        }
        return cleaned;
    }

    bool IsFloatWaveFormat(const WAVEFORMATEX* format)
    {
        if (!format)
        {
            return false;
        }
        if (format->wFormatTag == WAVE_FORMAT_IEEE_FLOAT)
        {
            return true;
        }
        if (format->wFormatTag == WAVE_FORMAT_EXTENSIBLE && format->cbSize >= 22)
        {
            const auto* ext = reinterpret_cast<const WAVEFORMATEXTENSIBLE*>(format);
            return IsEqualGUID(ext->SubFormat, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT) != FALSE;
        }
        return false;
    }

    bool IsPcm16WaveFormat(const WAVEFORMATEX* format)
    {
        if (!format)
        {
            return false;
        }
        if (format->wFormatTag == WAVE_FORMAT_PCM && format->wBitsPerSample == 16)
        {
            return true;
        }
        if (format->wFormatTag == WAVE_FORMAT_EXTENSIBLE && format->cbSize >= 22)
        {
            const auto* ext = reinterpret_cast<const WAVEFORMATEXTENSIBLE*>(format);
            return (IsEqualGUID(ext->SubFormat, KSDATAFORMAT_SUBTYPE_PCM) != FALSE) &&
                   (format->wBitsPerSample == 16);
        }
        return false;
    }

    float ComputeRmsEnergy(const float* samples, size_t count)
    {
        if (!samples || count == 0)
        {
            return 0.0f;
        }

        double sumSquares = 0.0;
        for (size_t i = 0; i < count; ++i)
        {
            double sample = static_cast<double>(samples[i]);
            sumSquares += sample * sample;
        }

        return static_cast<float>(std::sqrt(sumSquares / static_cast<double>(count)));
    }

    bool SaveWavFile16kHzMono(const std::wstring& filePath, const std::vector<float>& samples)
    {
        if (filePath.empty() || samples.empty())
        {
            return false;
        }

        std::ofstream out(filePath, std::ios::binary | std::ios::trunc);
        if (!out.is_open())
        {
            return false;
        }

        const uint32_t sampleRate = SttConstants::TARGET_SAMPLE_RATE;
        const uint16_t numChannels = 1;
        const uint16_t bitsPerSample = 16;
        const uint16_t blockAlign = numChannels * (bitsPerSample / 8);
        const uint32_t byteRate = sampleRate * blockAlign;
        const uint32_t dataBytes = static_cast<uint32_t>(samples.size() * sizeof(int16_t));
        const uint32_t riffChunkSize = 36 + dataBytes;

        out.write("RIFF", 4);
        out.write(reinterpret_cast<const char*>(&riffChunkSize), 4);
        out.write("WAVE", 4);
        out.write("fmt ", 4);
        const uint32_t fmtChunkSize = 16;
        const uint16_t audioFormat = 1;
        out.write(reinterpret_cast<const char*>(&fmtChunkSize), 4);
        out.write(reinterpret_cast<const char*>(&audioFormat), 2);
        out.write(reinterpret_cast<const char*>(&numChannels), 2);
        out.write(reinterpret_cast<const char*>(&sampleRate), 4);
        out.write(reinterpret_cast<const char*>(&byteRate), 4);
        out.write(reinterpret_cast<const char*>(&blockAlign), 2);
        out.write(reinterpret_cast<const char*>(&bitsPerSample), 2);
        out.write("data", 4);
        out.write(reinterpret_cast<const char*>(&dataBytes), 4);

        std::vector<int16_t> pcm16(samples.size());
        for (size_t i = 0; i < samples.size(); ++i)
        {
            float clamped = std::clamp(samples[i], -1.0f, 1.0f);
            pcm16[i] = static_cast<int16_t>(clamped * SttConstants::PCM16_SCALE_OUT);
        }

        out.write(reinterpret_cast<const char*>(pcm16.data()), dataBytes);
        out.flush();
        return out.good();
    }

    std::vector<float> ConvertAndResampleTo16kHzMono(
        const BYTE* rawData,
        UINT32 numFrames,
        const WAVEFORMATEX* waveFormat)
    {
        if (!rawData || numFrames == 0 || !waveFormat || waveFormat->nChannels == 0 || waveFormat->nSamplesPerSec == 0)
        {
            return {};
        }

        const UINT32 channels = waveFormat->nChannels;
        const UINT32 srcRate = waveFormat->nSamplesPerSec;
        std::vector<float> monoSamples(numFrames, 0.0f);

        if (IsFloatWaveFormat(waveFormat))
        {
            const float* floatPtr = reinterpret_cast<const float*>(rawData);
            for (UINT32 frame = 0; frame < numFrames; ++frame)
            {
                float sum = 0.0f;
                for (UINT32 ch = 0; ch < channels; ++ch)
                {
                    sum += floatPtr[frame * channels + ch];
                }
                monoSamples[frame] = std::clamp(sum / static_cast<float>(channels), -1.0f, 1.0f);
            }
        }
        else if (IsPcm16WaveFormat(waveFormat))
        {
            const int16_t* pcmPtr = reinterpret_cast<const int16_t*>(rawData);
            for (UINT32 frame = 0; frame < numFrames; ++frame)
            {
                float sum = 0.0f;
                for (UINT32 ch = 0; ch < channels; ++ch)
                {
                    sum += static_cast<float>(pcmPtr[frame * channels + ch]) / SttConstants::PCM16_SCALE_IN;
                }
                monoSamples[frame] = std::clamp(sum / static_cast<float>(channels), -1.0f, 1.0f);
            }
        }
        else
        {
            return {};
        }

        if (srcRate == SttConstants::TARGET_SAMPLE_RATE)
        {
            return monoSamples;
        }

        const double ratio = static_cast<double>(srcRate) / static_cast<double>(SttConstants::TARGET_SAMPLE_RATE);
        const size_t outFrames = static_cast<size_t>(static_cast<double>(numFrames) / ratio);
        if (outFrames == 0)
        {
            return {};
        }

        std::vector<float> resampled(outFrames, 0.0f);
        for (size_t i = 0; i < outFrames; ++i)
        {
            double srcPos = static_cast<double>(i) * ratio;
            size_t idx0 = static_cast<size_t>(srcPos);
            size_t idx1 = std::min(idx0 + 1, static_cast<size_t>(numFrames - 1));
            float frac = static_cast<float>(srcPos - static_cast<double>(idx0));
            resampled[i] = monoSamples[idx0] * (1.0f - frac) + monoSamples[idx1] * frac;
        }

        return resampled;
    }

    void OnGgmlAbortCallback(const char* errorMessage)
    {
        std::string msg = "GGML/CUDA abort: ";
        msg += (errorMessage ? errorMessage : "unknown error");
        OutputDebugStringA(msg.c_str());
    }

    void OnWhisperLogCallback(enum ggml_log_level level, const char* text, void* /*userData*/)
    {
        if (level != GGML_LOG_LEVEL_ERROR || !text)
        {
            return;
        }
        OutputDebugStringA(text);
    }
}

class WasapiAudioRecorder
{
public:
    WasapiAudioRecorder() = default;

    ~WasapiAudioRecorder()
    {
        Shutdown();
    }

    bool Initialize(std::string& outError)
    {
        if (m_initialized.load())
        {
            return true;
        }

        m_wakeEvent = CreateEventW(nullptr, FALSE, FALSE, nullptr);
        m_readyEvent = CreateEventW(nullptr, TRUE, FALSE, nullptr);
        if (!m_wakeEvent || !m_readyEvent)
        {
            outError = "Failed to create WASAPI synchronization events";
            Shutdown();
            return false;
        }

        {
            std::lock_guard<std::mutex> lock(m_bufferMutex);
            m_recordedSamples.reserve(SttConstants::INITIAL_AUDIO_BUFFER_SAMPLES);
        }

        m_running.store(true);
        m_deviceReady.store(false);
        m_captureThread = std::thread(&WasapiAudioRecorder::CaptureThreadProc, this);

        WaitForSingleObject(m_readyEvent, SttConstants::DEVICE_READY_WAIT_TIMEOUT_MS);
        if (!m_deviceReady.load())
        {
            outError = m_lastThreadError.empty()
                ? "Audio capture thread failed to initialize default microphone"
                : m_lastThreadError;
            Shutdown();
            return false;
        }

        m_initialized.store(true);
        return true;
    }

    void Shutdown()
    {
        m_capturing.store(false);
        m_running.store(false);
        m_recordingStartTick.store(0);

        if (m_wakeEvent)
        {
            SetEvent(m_wakeEvent);
        }

        if (m_captureThread.joinable())
        {
            m_captureThread.join();
        }

        if (m_wakeEvent)
        {
            CloseHandle(m_wakeEvent);
            m_wakeEvent = nullptr;
        }

        if (m_readyEvent)
        {
            CloseHandle(m_readyEvent);
            m_readyEvent = nullptr;
        }

        m_initialized.store(false);
        m_deviceReady.store(false);
    }

    bool StartRecording(std::string& outError)
    {
        if (!m_initialized.load())
        {
            if (!Initialize(outError))
            {
                return false;
            }
        }

        {
            std::lock_guard<std::mutex> lock(m_bufferMutex);
            m_recordedSamples.clear();
        }

        m_recordingStartTick.store(GetTickCount64());
        m_capturing.store(true);
        SetEvent(m_wakeEvent);
        return true;
    }

    std::vector<float> StopRecording()
    {
        m_capturing.store(false);
        m_recordingStartTick.store(0);

        std::vector<float> captured;
        {
            std::lock_guard<std::mutex> lock(m_bufferMutex);
            captured = m_recordedSamples;
            m_recordedSamples.clear();
        }

        float rms = ComputeRmsEnergy(captured.data(), captured.size());
        if (!captured.empty() && rms == 0.0f)
        {
            m_needsReinit.store(true);
            if (m_wakeEvent)
            {
                SetEvent(m_wakeEvent);
            }
        }

        return captured;
    }

    void CancelRecording()
    {
        m_capturing.store(false);
        m_recordingStartTick.store(0);
        std::lock_guard<std::mutex> lock(m_bufferMutex);
        m_recordedSamples.clear();
    }

    bool IsRecording() const
    {
        return m_capturing.load();
    }

    uint64_t GetRecordingMs() const
    {
        if (!m_capturing.load())
        {
            return 0;
        }
        uint64_t startTick = m_recordingStartTick.load();
        if (startTick == 0)
        {
            return 0;
        }
        uint64_t nowTick = GetTickCount64();
        return nowTick >= startTick ? (nowTick - startTick) : 0;
    }

private:
    void CaptureThreadProc()
    {
        HRESULT hrCom = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
        bool comInitialized = SUCCEEDED(hrCom);

        IMMDeviceEnumerator* enumerator = nullptr;
        IMMDevice* device = nullptr;
        IAudioClient* audioClient = nullptr;
        IAudioCaptureClient* captureClient = nullptr;
        WAVEFORMATEX* mixFormat = nullptr;

        auto releaseEndpoint = [&]()
        {
            if (audioClient)
            {
                audioClient->Stop();
            }
            if (mixFormat)
            {
                CoTaskMemFree(mixFormat);
                mixFormat = nullptr;
            }
            if (captureClient)
            {
                captureClient->Release();
                captureClient = nullptr;
            }
            if (audioClient)
            {
                audioClient->Release();
                audioClient = nullptr;
            }
            if (device)
            {
                device->Release();
                device = nullptr;
            }
        };

        auto cleanup = [&]()
        {
            releaseEndpoint();
            if (enumerator)
            {
                enumerator->Release();
                enumerator = nullptr;
            }
            if (comInitialized)
            {
                CoUninitialize();
            }
        };

        auto openDefaultEndpoint = [&]() -> bool
        {
            releaseEndpoint();

            HRESULT hrOpen = enumerator->GetDefaultAudioEndpoint(eCapture, eConsole, &device);
            if (FAILED(hrOpen) || !device)
            {
                m_lastThreadError = "GetDefaultAudioEndpoint(eCapture) failed";
                return false;
            }

            hrOpen = device->Activate(IID_IAudioClient_Local, CLSCTX_ALL, nullptr, reinterpret_cast<void**>(&audioClient));
            if (FAILED(hrOpen) || !audioClient)
            {
                m_lastThreadError = "IMMDevice::Activate(IAudioClient) failed";
                releaseEndpoint();
                return false;
            }

            hrOpen = audioClient->GetMixFormat(&mixFormat);
            if (FAILED(hrOpen) || !mixFormat)
            {
                m_lastThreadError = "IAudioClient::GetMixFormat failed";
                releaseEndpoint();
                return false;
            }

            hrOpen = audioClient->Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                0,
                SttConstants::WASAPI_BUFFER_DURATION,
                0,
                mixFormat,
                nullptr);
            if (FAILED(hrOpen))
            {
                m_lastThreadError = "IAudioClient::Initialize failed";
                releaseEndpoint();
                return false;
            }

            hrOpen = audioClient->GetService(IID_IAudioCaptureClient_Local, reinterpret_cast<void**>(&captureClient));
            if (FAILED(hrOpen) || !captureClient)
            {
                m_lastThreadError = "IAudioClient::GetService(IAudioCaptureClient) failed";
                releaseEndpoint();
                return false;
            }

            hrOpen = audioClient->Start();
            if (FAILED(hrOpen))
            {
                m_lastThreadError = "IAudioClient::Start failed";
                releaseEndpoint();
                return false;
            }

            return true;
        };

        HRESULT hr = CoCreateInstance(
            CLSID_MMDeviceEnumerator_Local,
            nullptr,
            CLSCTX_ALL,
            IID_IMMDeviceEnumerator_Local,
            reinterpret_cast<void**>(&enumerator));
        if (FAILED(hr) || !enumerator)
        {
            m_lastThreadError = "CoCreateInstance(MMDeviceEnumerator) failed";
            SetEvent(m_readyEvent);
            cleanup();
            return;
        }

        if (!openDefaultEndpoint())
        {
            SetEvent(m_readyEvent);
            cleanup();
            return;
        }

        m_deviceReady.store(true);
        SetEvent(m_readyEvent);

        const size_t maxAllowedSamples = SttConstants::TARGET_SAMPLE_RATE * SttConstants::MAX_RECORDING_SECONDS;

        while (m_running.load())
        {
            WaitForSingleObject(m_wakeEvent, SttConstants::CAPTURE_POLL_INTERVAL_MS);
            if (!m_running.load())
            {
                break;
            }

            if (m_needsReinit.exchange(false) || !captureClient)
            {
                openDefaultEndpoint();
                if (!captureClient)
                {
                    continue;
                }
            }

            UINT32 packetLength = 0;
            hr = captureClient->GetNextPacketSize(&packetLength);
            if (FAILED(hr))
            {
                m_needsReinit.store(true);
                continue;
            }

            while (SUCCEEDED(hr) && packetLength > 0)
            {
                BYTE* data = nullptr;
                UINT32 numFramesAvailable = 0;
                DWORD flags = 0;

                hr = captureClient->GetBuffer(&data, &numFramesAvailable, &flags, nullptr, nullptr);
                if (FAILED(hr))
                {
                    m_needsReinit.store(true);
                    break;
                }

                if (m_capturing.load() && numFramesAvailable > 0)
                {
                    if (flags & AUDCLNT_BUFFERFLAGS_SILENT)
                    {
                        const size_t silentSamples = static_cast<size_t>(
                            static_cast<double>(numFramesAvailable) *
                            static_cast<double>(SttConstants::TARGET_SAMPLE_RATE) /
                            static_cast<double>(mixFormat->nSamplesPerSec));
                        std::lock_guard<std::mutex> lock(m_bufferMutex);
                        if (m_recordedSamples.size() + silentSamples <= maxAllowedSamples)
                        {
                            m_recordedSamples.insert(m_recordedSamples.end(), silentSamples, 0.0f);
                        }
                    }
                    else
                    {
                        std::vector<float> chunk = ConvertAndResampleTo16kHzMono(data, numFramesAvailable, mixFormat);
                        if (!chunk.empty())
                        {
                            std::lock_guard<std::mutex> lock(m_bufferMutex);
                            if (m_recordedSamples.size() + chunk.size() <= maxAllowedSamples)
                            {
                                m_recordedSamples.insert(m_recordedSamples.end(), chunk.begin(), chunk.end());
                            }
                        }
                    }
                }

                captureClient->ReleaseBuffer(numFramesAvailable);
                hr = captureClient->GetNextPacketSize(&packetLength);
            }
        }

        cleanup();
    }

    std::atomic<bool> m_initialized{ false };
    std::atomic<bool> m_running{ false };
    std::atomic<bool> m_capturing{ false };
    std::atomic<uint64_t> m_recordingStartTick{ 0 };
    std::thread m_captureThread;
    HANDLE m_wakeEvent{ nullptr };
    HANDLE m_readyEvent{ nullptr };
    std::atomic<bool> m_deviceReady{ false };
    std::atomic<bool> m_needsReinit{ false };
    std::string m_lastThreadError;

    mutable std::mutex m_bufferMutex;
    std::vector<float> m_recordedSamples;
};

class SttRuntimeBridge
{
public:
    bool Initialize(
        const std::wstring& whisperDllPath,
        const std::wstring& modelPath,
        const std::wstring& wavDumpDir,
        bool useGpu,
        std::string& outError)
    {
        std::lock_guard<std::mutex> lock(m_mutex);

        m_wavDumpDir = wavDumpDir;

        if (m_ctx && m_loadedDllPath == whisperDllPath && m_loadedModelPath == modelPath)
        {
            return true;
        }

        ReleaseModelLocked();

        DWORD dllAttrs = GetFileAttributesW(whisperDllPath.c_str());
        if (dllAttrs == INVALID_FILE_ATTRIBUTES || (dllAttrs & FILE_ATTRIBUTE_DIRECTORY))
        {
            outError = "Whisper DLL not found: " + WideToUtf8(whisperDllPath);
            m_lastError = outError;
            return false;
        }

        DWORD modelAttrs = GetFileAttributesW(modelPath.c_str());
        if (modelAttrs == INVALID_FILE_ATTRIBUTES || (modelAttrs & FILE_ATTRIBUTE_DIRECTORY))
        {
            outError = "Whisper model file not found: " + WideToUtf8(modelPath);
            m_lastError = outError;
            return false;
        }

        _putenv("GGML_CUDA_NO_PINNED=1");
        _putenv("GGML_CUDA_DISABLE_FUSION=1");
        _putenv("GGML_CUDA_NO_VMM=1");
        SetEnvironmentVariableA("GGML_CUDA_NO_PINNED", "1");
        SetEnvironmentVariableA("GGML_CUDA_DISABLE_FUSION", "1");
        SetEnvironmentVariableA("GGML_CUDA_NO_VMM", "1");

        if (!LoadWhisperDllLocked(whisperDllPath, outError))
        {
            m_lastError = outError;
            return false;
        }

        m_api.logSet(OnWhisperLogCallback, nullptr);

        whisper_context_params cparams = m_api.contextDefaultParams();
        cparams.use_gpu = useGpu;
        cparams.flash_attn = false;

        std::string utf8ModelPath = WideToUtf8(modelPath);
        m_ctx = m_api.initFromFileWithParams(utf8ModelPath.c_str(), cparams);
        if (!m_ctx)
        {
            outError = "whisper_init_from_file_with_params failed for: " + utf8ModelPath;
            m_lastError = outError;
            return false;
        }

        m_loadedDllPath = whisperDllPath;
        m_loadedModelPath = modelPath;
        m_lastError.clear();
        m_modelReady.store(true);

        std::string recorderErr;
        {
            std::lock_guard<std::mutex> recLock(m_recorderMutex);
            m_recorder.Initialize(recorderErr);
        }
        return true;
    }

    void Shutdown()
    {
        std::lock_guard<std::mutex> lock(m_mutex);
        {
            std::lock_guard<std::mutex> recLock(m_recorderMutex);
            m_recorder.Shutdown();
        }
        ReleaseModelLocked();
        if (m_api.moduleHandle)
        {
            FreeLibrary(m_api.moduleHandle);
            m_api = WhisperDynamicApi{};
        }
    }

    void GetStatus(SttStatusInfo* outStatus, std::string& outError) const
    {
        // Keep status polling lock-free relative to Whisper model load/inference.
        const bool ready = m_modelReady.load();
        if (outStatus)
        {
            outStatus->available = ready;
            outStatus->modelLoaded = ready;
            outStatus->recording = m_recorder.IsRecording();
            outStatus->recordingMs = m_recorder.GetRecordingMs();
        }
        std::unique_lock<std::mutex> lock(m_mutex, std::try_to_lock);
        if (lock.owns_lock())
        {
            outError = m_lastError;
        }
        else
        {
            outError.clear();
        }
    }

    bool StartRecording(std::string& outError)
    {
        // WASAPI capture does not depend on Whisper GPU context, so recording can start
        // immediately on boot/restart while the model finishes preloading in parallel.
        std::lock_guard<std::mutex> recLock(m_recorderMutex);
        if (!m_recorder.StartRecording(outError))
        {
            return false;
        }
        return true;
    }

    bool StopAndTakeSamples(std::vector<float>& outSamples, std::string& outError)
    {
        std::lock_guard<std::mutex> recLock(m_recorderMutex);
        outSamples = m_recorder.StopRecording();
        outError.clear();
        return true;
    }

    bool StopAndTranscribe(
        std::string& outText,
        SttTranscribeOutput& outMetrics,
        std::string& outError)
    {
        std::vector<float> samples;
        {
            std::lock_guard<std::mutex> recLock(m_recorderMutex);
            samples = m_recorder.StopRecording();
        }

        std::lock_guard<std::mutex> lock(m_mutex);
        if (!m_wavDumpDir.empty() && !samples.empty())
        {
            std::wstring wavPath = m_wavDumpDir;
            if (wavPath.back() != L'\\' && wavPath.back() != L'/')
            {
                wavPath.push_back(L'\\');
            }
            wavPath += L"LastRecording.wav";
            SaveWavFile16kHzMono(wavPath, samples);
        }

        return TranscribeSamplesLocked(samples.data(), samples.size(), outText, outMetrics, outError);
    }

    bool CancelRecording(std::string& outError)
    {
        std::lock_guard<std::mutex> recLock(m_recorderMutex);
        m_recorder.CancelRecording();
        outError.clear();
        return true;
    }

    bool TranscribeSamples(
        const float* samples,
        size_t sampleCount,
        std::string& outText,
        SttTranscribeOutput& outMetrics,
        std::string& outError)
    {
        std::lock_guard<std::mutex> lock(m_mutex);
        return TranscribeSamplesLocked(samples, sampleCount, outText, outMetrics, outError);
    }

private:
    bool LoadWhisperDllLocked(const std::wstring& whisperDllPath, std::string& outError)
    {
        if (m_api.moduleHandle && m_loadedDllPath == whisperDllPath)
        {
            return true;
        }

        if (m_api.moduleHandle)
        {
            FreeLibrary(m_api.moduleHandle);
            m_api = WhisperDynamicApi{};
        }

        size_t slashPos = whisperDllPath.find_last_of(L"\\/");
        if (slashPos != std::wstring::npos)
        {
            std::wstring dllDir = whisperDllPath.substr(0, slashPos);
            SetDllDirectoryW(dllDir.c_str());
        }

        HMODULE hMod = LoadLibraryExW(
            whisperDllPath.c_str(),
            nullptr,
            LOAD_WITH_ALTERED_SEARCH_PATH);
        if (!hMod)
        {
            DWORD errCode = GetLastError();
            std::ostringstream oss;
            oss << "LoadLibraryExW failed for " << WideToUtf8(whisperDllPath) << " (Win32 error " << errCode << ")";
            outError = oss.str();
            return false;
        }

        m_api.moduleHandle = hMod;
        m_api.logSet = reinterpret_cast<FnWhisperLogSet>(GetProcAddress(hMod, "whisper_log_set"));
        m_api.contextDefaultParams = reinterpret_cast<FnWhisperContextDefaultParams>(
            GetProcAddress(hMod, "whisper_context_default_params"));
        m_api.initFromFileWithParams = reinterpret_cast<FnWhisperInitFromFileWithParams>(
            GetProcAddress(hMod, "whisper_init_from_file_with_params"));
        m_api.freeContext = reinterpret_cast<FnWhisperFree>(GetProcAddress(hMod, "whisper_free"));
        m_api.fullDefaultParams = reinterpret_cast<FnWhisperFullDefaultParams>(
            GetProcAddress(hMod, "whisper_full_default_params"));
        m_api.full = reinterpret_cast<FnWhisperFull>(GetProcAddress(hMod, "whisper_full"));
        m_api.fullNSegments = reinterpret_cast<FnWhisperFullNSegments>(
            GetProcAddress(hMod, "whisper_full_n_segments"));
        m_api.fullGetSegmentText = reinterpret_cast<FnWhisperFullGetSegmentText>(
            GetProcAddress(hMod, "whisper_full_get_segment_text"));

        if (!m_api.logSet ||
            !m_api.contextDefaultParams ||
            !m_api.initFromFileWithParams ||
            !m_api.freeContext ||
            !m_api.fullDefaultParams ||
            !m_api.full ||
            !m_api.fullNSegments ||
            !m_api.fullGetSegmentText)
        {
            outError = "whisper.dll is missing one or more required exported functions";
            FreeLibrary(hMod);
            m_api = WhisperDynamicApi{};
            return false;
        }

        HMODULE hGgmlBase = GetModuleHandleW(L"ggml-base.dll");
        if (!hGgmlBase)
        {
            hGgmlBase = GetModuleHandleW(L"ggml.dll");
        }
        if (hGgmlBase)
        {
            auto fnSetAbort = reinterpret_cast<FnGgmlSetAbortCallback>(
                GetProcAddress(hGgmlBase, "ggml_set_abort_callback"));
            if (fnSetAbort)
            {
                fnSetAbort(OnGgmlAbortCallback);
            }
        }

        return true;
    }

    void ReleaseModelLocked()
    {
        m_modelReady.store(false);
        if (m_ctx && m_api.freeContext)
        {
            m_api.freeContext(m_ctx);
        }
        m_ctx = nullptr;
    }

    bool TranscribeSamplesLocked(
        const float* samples,
        size_t sampleCount,
        std::string& outText,
        SttTranscribeOutput& outMetrics,
        std::string& outError)
    {
        outText.clear();
        outMetrics.durationMs = static_cast<uint64_t>((sampleCount * 1000ULL) / SttConstants::TARGET_SAMPLE_RATE);
        outMetrics.rms = ComputeRmsEnergy(samples, sampleCount);

        if (!m_ctx)
        {
            outError = m_lastError.empty()
                ? "Speech recognition engine is not initialized"
                : m_lastError;
            return false;
        }

        if (!samples || sampleCount < SttConstants::MIN_VALID_AUDIO_SAMPLES)
        {
            return true;
        }

        if (outMetrics.rms < SttConstants::MIN_SPEECH_RMS_THRESHOLD)
        {
            return true;
        }

        std::vector<float> paddedSamples(samples, samples + sampleCount);
        paddedSamples.insert(paddedSamples.end(), SttConstants::TRAILING_SILENCE_PAD_SAMPLES, 0.0f);

        SYSTEM_INFO sysInfo = {};
        GetSystemInfo(&sysInfo);
        int logicalCores = static_cast<int>(sysInfo.dwNumberOfProcessors);
        int nThreads = std::clamp(
            logicalCores / 2,
            SttConstants::MIN_WHISPER_THREADS,
            SttConstants::MAX_WHISPER_THREADS);

        whisper_full_params wparams = m_api.fullDefaultParams(WHISPER_SAMPLING_GREEDY);
        wparams.print_progress = false;
        wparams.print_special = false;
        wparams.print_realtime = false;
        wparams.print_timestamps = false;
        wparams.translate = false;
        wparams.single_segment = false;
        wparams.no_context = true;
        wparams.language = "ru";
        wparams.detect_language = false;
        wparams.suppress_blank = true;
        wparams.suppress_nst = true;
        wparams.temperature = 0.0f;
        wparams.greedy.best_of = 1;
        wparams.no_speech_thold = SttConstants::WHISPER_NO_SPEECH_THOLD;
        wparams.logprob_thold = SttConstants::WHISPER_LOGPROB_THOLD;
        wparams.initial_prompt = SttConstants::WHISPER_MULTILINGUAL_PROMPT;
        wparams.carry_initial_prompt = true;
        wparams.n_threads = nThreads;

        int rc = m_api.full(
            m_ctx,
            wparams,
            paddedSamples.data(),
            static_cast<int>(paddedSamples.size()));
        if (rc != 0)
        {
            outError = "whisper_full failed with code " + std::to_string(rc);
            return false;
        }

        std::string rawTranscript;
        const int nSegments = m_api.fullNSegments(m_ctx);
        for (int i = 0; i < nSegments; ++i)
        {
            const char* segText = m_api.fullGetSegmentText(m_ctx, i);
            if (segText)
            {
                rawTranscript += segText;
            }
        }

        outText = PostProcessTranscript(rawTranscript);
        return true;
    }

    mutable std::mutex m_mutex;
    mutable std::mutex m_recorderMutex;
    std::atomic<bool> m_modelReady{ false };
    WhisperDynamicApi m_api;
    whisper_context* m_ctx{ nullptr };
    std::wstring m_loadedDllPath;
    std::wstring m_loadedModelPath;
    std::wstring m_wavDumpDir;
    std::string m_lastError;
    WasapiAudioRecorder m_recorder;
};

static SttRuntimeBridge g_sttBridge;

extern "C"
{
    bool SttInitialize(
        const wchar_t* whisperDllPath,
        const wchar_t* modelPath,
        const wchar_t* wavDumpDir,
        bool useGpu,
        char* errBuf,
        size_t errCap)
    {
        std::string err;
        bool ok = g_sttBridge.Initialize(
            whisperDllPath ? std::wstring(whisperDllPath) : std::wstring(),
            modelPath ? std::wstring(modelPath) : std::wstring(),
            wavDumpDir ? std::wstring(wavDumpDir) : std::wstring(),
            useGpu,
            err);
        CopyToCBuffer(err, errBuf, errCap);
        return ok;
    }

    void SttShutdown(void)
    {
        g_sttBridge.Shutdown();
    }

    void SttGetStatus(
        SttStatusInfo* outStatus,
        char* errBuf,
        size_t errCap)
    {
        std::string err;
        g_sttBridge.GetStatus(outStatus, err);
        CopyToCBuffer(err, errBuf, errCap);
    }

    bool SttStartRecording(
        char* errBuf,
        size_t errCap)
    {
        std::string err;
        bool ok = g_sttBridge.StartRecording(err);
        CopyToCBuffer(err, errBuf, errCap);
        return ok;
    }

    bool SttStopAndTranscribe(
        char* outText,
        size_t outTextCap,
        SttTranscribeOutput* outMetrics,
        char* errBuf,
        size_t errCap)
    {
        std::string text;
        SttTranscribeOutput metrics{ 0, 0.0f };
        std::string err;
        bool ok = g_sttBridge.StopAndTranscribe(text, metrics, err);
        CopyToCBuffer(text, outText, outTextCap);
        if (outMetrics)
        {
            *outMetrics = metrics;
        }
        CopyToCBuffer(err, errBuf, errCap);
        return ok;
    }

    bool SttStopAndTakeSamples(
        float** outSamples,
        size_t* outCount,
        char* errBuf,
        size_t errCap)
    {
        if (outSamples)
        {
            *outSamples = nullptr;
        }
        if (outCount)
        {
            *outCount = 0;
        }

        std::vector<float> samples;
        std::string err;
        bool ok = g_sttBridge.StopAndTakeSamples(samples, err);
        if (!ok)
        {
            CopyToCBuffer(err, errBuf, errCap);
            return false;
        }

        if (!samples.empty() && outSamples && outCount)
        {
            const size_t byteCount = samples.size() * sizeof(float);
            float* buf = static_cast<float*>(std::malloc(byteCount));
            if (!buf)
            {
                CopyToCBuffer("Failed to allocate buffer for captured audio samples", errBuf, errCap);
                return false;
            }
            std::memcpy(buf, samples.data(), byteCount);
            *outSamples = buf;
            *outCount = samples.size();
        }

        CopyToCBuffer(err, errBuf, errCap);
        return true;
    }

    void SttFreeSamples(float* samples)
    {
        std::free(samples);
    }

    bool SttCancelRecording(
        char* errBuf,
        size_t errCap)
    {
        std::string err;
        bool ok = g_sttBridge.CancelRecording(err);
        CopyToCBuffer(err, errBuf, errCap);
        return ok;
    }

    bool SttTranscribeSamples(
        const float* samples,
        size_t sampleCount,
        char* outText,
        size_t outTextCap,
        SttTranscribeOutput* outMetrics,
        char* errBuf,
        size_t errCap)
    {
        std::string text;
        SttTranscribeOutput metrics{ 0, 0.0f };
        std::string err;
        bool ok = g_sttBridge.TranscribeSamples(samples, sampleCount, text, metrics, err);
        CopyToCBuffer(text, outText, outTextCap);
        if (outMetrics)
        {
            *outMetrics = metrics;
        }
        CopyToCBuffer(err, errBuf, errCap);
        return ok;
    }

    float SttComputeRms(
        const float* samples,
        size_t sampleCount)
    {
        return ComputeRmsEnergy(samples, sampleCount);
    }

    void SttCleanAndFilterTranscript(
        const char* rawUtf8,
        char* outText,
        size_t outTextCap)
    {
        std::string cleaned = PostProcessTranscript(rawUtf8 ? std::string(rawUtf8) : std::string());
        CopyToCBuffer(cleaned, outText, outTextCap);
    }
}
