# RustUsbNet — USB-C 인터넷 공유 (순수 Rust)

안드로이드 폰 두 대를 **USB-C 케이블로 직접 연결**해, 한 폰의 인터넷을 다른 폰으로 넘겨 주는 앱입니다.
루팅 없이, 외부 라이브러리 없이 동작합니다.

* 자바/Kotlin 쪽: Android SDK 표준 API 만 (AndroidX 없음, 레이아웃 XML 없이 코드로 화면 구성)
* Rust 쪽: **외부 크레이트 0개** — `std` 와 안드로이드 bionic 의 `dup`/`poll`/`shutdown` 심볼만 사용

## 어떻게 동작하나

```
[받는 폰]                                                        [주는 폰]
앱들 ──► TUN (10.66.0.2/24) ──► 경량 TCP/UDP 스택 ──► 프레임 ──► USB-C ──► 프레임 ──► 중계 ──► 진짜 인터넷
         VpnService                (SYN+ACK, 순번, NAT)      CRC16      AOA 2.0       std::net
```

1. **USB-C 물리 계층** — 두 폰을 케이블로 이으면 한쪽이 USB Host, 다른 쪽이 Device 가 됩니다.
   * Host 인 폰은 AOA 2.0 컨트롤 전송(`51` get protocol, `52` send string, `53` start accessory)으로
     상대 폰을 **액세서리**로 전환하고, 재열거된 BULK IN/OUT 으로 바이트를 주고받습니다.
     문자열은 규격대로 **UTF-8 + NUL** 로 보냅니다(설명자가 `accessory_filter.xml` 과 맞아야 상대 폰이 앱을 찾습니다).
     재열거된 기기는 VID `18D1`, PID `2D00`~`2D05` 를 모두 액세서리로 인식합니다.
   * Device 인 폰은 `ACTION_USB_ACCESSORY_ATTACHED` 로 앱이 연결되면 `openAccessory()` 의
     파일 스트림을 씁니다.
   * 어느 쪽이 Host 가 되든 **같은 양방향 바이트 스트림** 하나로 추상화되어 Rust 코어에 들어갑니다.
2. **프레이밍** — `type(1) | flags(1) | length(2) | session(4) | payload | CRC16` 형식으로
   TCP/UDP 흐름을 다중화합니다. 한 프레임은 **32KB** 까지 실을 수 있고(구버전 상대와는 HELLO 로
   판을 확인해 1.4KB 로 낮춥니다), CRC 가 틀린 프레임은 버리고 계속 읽습니다.
3. **받는 폰(클라이언트)** — `VpnService` 로 TUN 을 열어 모든 트래픽을 받습니다.
   앱이 보낸 SYN 에는 직접 SYN+ACK 로 답하고(폰 입장에서 상대 서버인 척), 앱 데이터를
   `MSG_TCP_DATA` 로 넘깁니다. 서버가 돌려준 데이터는 순번을 맞춰 다시 TCP 세그먼트로 만듭니다.
   UDP 는 로컬 포트+목적지 단위 NAT 표로, ICMP ping 은 터널에서 바로 응답합니다.
4. **주는 폰(서버)** — `MSG_TCP_OPEN` 을 받으면 `TcpStream::connect_timeout` 으로 실제 인터넷에
   연결해 양방향으로 복사하고, UDP 는 세션마다 `UdpSocket` 을 열어 중계합니다.

USB 파이프는 신뢰할 수 있는 바이트 스트림으로 보므로 TCP 재전송은 하지 않습니다.

## 쓰는 법

1. 두 폰 모두에 APK 를 설치합니다.
2. **① 양쪽 폰에서 모드를 고릅니다** — 인터넷을 **주는** 폰은 **[인터넷 주기]**, 받는 폰은 **[인터넷 받기]**
   (받는 폰은 VPN 동의를 허용합니다. "USB 인터넷 앱으로 열기" 선택창이 뜨면 이 앱을 고르세요.)
3. **② 그다음 USB-C 케이블로 두 폰을 연결합니다.**
   화면에도 지금 해야 할 단계가 ①②로 표시됩니다(현재 단계가 밝게).
4. 상태 화면에 `USB Host 로 연결됨` / `USB 장치(액세서리)로 연결됨` 과
   `상대 폰: 주는 폰과 연결됨` 이 보이면 성공입니다. 받는 폰의 모든 앱이 터널을 씁니다.
5. 케이블이 잠깐 뽑혔다 다시 꽂히면 **1초 뒤 자동으로 다시 붙습니다**(중복 연결 없이 조용히 재시도).
6. 끊을 때는 **[중지]**.

## 화면

* USB 연결 상태(미연결 / Host / 액세서리), 현재 모드, 상대 폰 역할
* 실시간 송수신량(누적 + 속도), 활성 연결 수, 왕복 지연(PING/PONG)
* 상태 로그 (USB 이벤트, TCP 연결, 실패 사유)

## 빌드

Gradle 없이 `aapt2` + `javac` + `d8` + `apksigner` 로 만듭니다.

```sh
# 필요: rustc(aarch64-linux-android 타깃), Android SDK build-tools 34, JDK 17, NDK 링커
sh build.sh              # Rust + Java + 서명된 APK  -> dist/RustUsbNet-v1.0.3.apk
sh build.sh --no-rust    # 캐시된 .so 로 APK 만 다시
```

테스트(호스트에서 전부 실행, 실제 루프백 서버까지):

```sh
cd rust && cargo test
```

* CRC/IPv4/TCP/UDP 체크섬, 프레이밍(손상 프레임 건너뛰기 포함)
* TCP 상태머신(SYN→SYN+ACK→데이터→FIN)
* **실제 `127.0.0.1` TCP·UDP 서버를 상대로 한 종단 간 중계** — 앱 패킷 → 터널 → USB(유닉스 소켓)
  → 중계 → 진짜 서버 → 되돌아오기
* 연결 실패 시 RST, ICMP echo 응답, HELLO 역할 교환

## 확인된 한계

* 두 폰 모두 이 앱이 필요합니다(표준 USB 테더링과 다른 방식).
* 상대 폰이 AOA(액세서리) 모드를 지원해야 합니다. 지원하지 않으면 로그에 그렇게 표시됩니다.
* USB-C 케이블은 데이터 전송이 되는 것을 써야 합니다(충전 전용 케이블 불가).
* 받는 폰에서 ping 은 터널이 만든 로컬 응답입니다(실제 ICMP 는 비루팅 앱이 보낼 수 없음).
* 안드로이드의 VPN 은 한 번에 하나만 활성화되므로, 다른 VPN 앱과 동시에 쓸 수 없습니다.

## 구조

```
rust/usbnet-core/src/
  crc.rs        CRC-16/CCITT
  frame.rs      프레이밍(길이/타입/세션/CRC16)
  ipv4.rs       IPv4 헤더 + 체크섬
  tcpseg.rs     TCP 세그먼트 + 의사헤더 체크섬 + MSS 옵션
  udpseg.rs     UDP 데이터그램
  icmpv4.rs     Echo 응답
  client.rs     TUN ↔ 경량 TCP/UDP 스택 ↔ 프레임
  server.rs     프레임 ↔ std::net 중계
  native/       안드로이드 접착제(JNI + fd 읽기/쓰기 스레드)
app/java/com/hsh/usbnet/
  MainActivity.java   화면
  UsbNetService.java  VpnService + 포그라운드 서비스
  UsbLink.java        AOA 2.0 / 액세서리 / BULK 파이프
  Native.java         JNI 선언
```

## 라이선스

MIT
