// From repo root: c++ -std=c++11 tests/manual/arduino_gpio_write.cpp -o /tmp/gpio-write && /tmp/gpio-write
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <sstream>
#include <string>

struct MockSerial : std::ostringstream {
  const char* input;
  void begin(int) {}
  int available() { return *input != '\0'; }
  char read() { return *input++; }
  template <typename T> void print(T value) { *this << value; }
  void println(const char* value = "") { *this << value << '\n'; }
} Serial;

enum { LOW = 0, HIGH = 1, INPUT = 0, OUTPUT = 1 };
std::ostringstream gpio;
void pinMode(int pin, int mode) { gpio << "mode(" << pin << "," << mode << ")"; }
void digitalWrite(int pin, int value) { gpio << "write(" << pin << "," << value << ")"; }
int digitalRead(int) { return LOW; }

#include "../../firmware/arduino/arduino.ino"

bool check(const std::string& args, const std::string& expectedCalls = "") {
  Serial.str("");
  gpio.str("");
  const std::string request = R"({"id":"7","cmd":"gpio_write","args":)" + args + "}\n";
  Serial.input = request.c_str();
  loop();
  if (args == R"({"pin":13})") {
    std::printf("Missing value: %s", Serial.str().c_str());
  }
  const bool responseOk = expectedCalls.empty()
      ? Serial.str().find(R"({"id":"7","ok":false,"result":"","error":")") == 0
      : Serial.str() == "{\"id\":\"7\",\"ok\":true,\"result\":\"done\"}\n";
  if (responseOk && gpio.str() == expectedCalls) return true;
  std::fprintf(stderr, "args=%s -> %s %s", args.c_str(), gpio.str().c_str(), Serial.str().c_str());
  return false;
}

int main() {
  setup();
  bool ok = check(R"({"pin":13})");
  ok &= check(R"({"value":1})");
  ok &= check(R"({"pin":14,"value":1})");
  ok &= check(R"({"pin":null,"value":1})");
  ok &= check(R"({"pin":13,"value":1,"value":0})");
  ok &= check(R"({"pin":13},"value":1)");
  ok &= check(R"({"pin":13,"value":1},"args":{"pin":13})");
  ok &= check(R"({"pin":13,"other":{"value":1}})");
  for (const char* invalid : {"-1", "2", "65537", "null", "true", "\"1\"", "1.5", "1e0", "01", "1x", ""}) {
    ok &= check(std::string(R"({"pin":13,"value":)") + invalid + "}");
  }
  for (int i = 0; i <= 13; ++i) {
    const std::string pin = std::to_string(i);
    const std::string calls = "mode(" + pin + ",1)write(" + pin + ",";
    ok &= check("{\"pin\":" + pin + ",\"value\":1}", calls + "1)");
    ok &= check("{\"value\": 0 , \"pin\":" + pin + "}", calls + "0)");
  }
  if (!ok) return 1;
  std::puts("gpio_write: invalid requests left GPIO untouched, LOW and HIGH passed on pins 0-13");
}
