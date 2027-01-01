# Audit sympatch 0.7.0

> Báo cáo này ghi nhận lỗi và số dòng tại commit gốc. Bản 0.7.1 đã thay đổi mã sau audit. Xem các ca hồi quy trong [audit_regressions.rs](tests/audit_regressions.rs), [e2e_cli_mcp.rs](tests/e2e_cli_mcp.rs) và [v07_semantic_refactor.rs](tests/v07_semantic_refactor.rs). Phạm vi hook và các giới hạn hiện tại được ghi trong [README](README.md).

Ngày 01/01/2027 · commit `30703ac` · Windows · Rust 1.100.1

**Khuyến nghị giữ bước xem diff trước khi cho agent tự ghi hàng loạt.** Rủi ro lớn nhất là ghi thành công nhưng sửa ngoài vùng người dùng yêu cầu. Đã thấy cả trường hợp chương trình vẫn hợp lệ về cú pháp và giá trị dữ liệu bị đổi.

## Quyết định ưu tiên

| Thứ tự | Việc nên làm | Điều kiện để coi là xong |
| --- | --- | --- |
| Ngay | Cô lập lịch sử khi chạy test local, mục 01 | Một giao dịch có sẵn vẫn còn nguyên sau cả bộ test |
| 1 | Chặn các thao tác sửa nhầm vùng, nhầm file và nhầm chế độ, mục 02–06 và 22–24 | So sánh byte trước và sau ngoài vùng dự kiến. Nếu chưa xác định được vùng an toàn, từ chối thao tác |
| 2 | Sửa đường ghi file, nhật ký và retry, mục 07–13 | Không ghi khi chuẩn bị nhật ký thất bại. Không báo đã phục hồi khi còn lỗi. Hai retry đồng thời chỉ ghi một lần |
| 3 | Sửa kiểm tra compiler, rename và hook, mục 14–21 | Kết quả phải phản ánh đúng file đã kiểm tra, đúng phiên bản và đúng phạm vi |
| Sau đó | Sửa kết quả phân tích và đo lường, mục 25–30 | Các giới hạn, kết quả bị cắt và tính năng chưa hỗ trợ đều được báo rõ |

**Cách đọc.** Các ví dụ có kết quả thực tế đã được thử với file tạm. Ghi chú **Đọc mã** là nhận định từ đường chạy trong source, chưa tái hiện riêng. P1 là nguy cơ mất dữ liệu, ghi nhầm hoặc bỏ qua một kiểm tra quan trọng. P2 là lỗi quy trình hoặc kết quả thiếu chính xác. P3 là cải thiện hiệu năng và tài liệu. Số thứ tự chỉ nhóm vấn đề, không phải số lỗi độc lập.

## Bảo vệ dữ liệu khi phát triển

### 01 · P1 · Chạy test local có thể làm mất lịch sử undo thật

[history.rs L146–154](src/history.rs#L146) · [L273–277](src/history.rs#L273) · [CI L14](.github/workflows/ci.yml#L14) · [README L98](README.md#L98)

Thư viện được liên kết vào integration test không có `cfg(test)` như unit test. CI đặt `SYMPATCH_DISABLE_HISTORY=1`, còn lệnh trong README chạy trực tiếp. Mình tạo một giao dịch mẫu trong thư mục lịch sử riêng, bật history rồi chạy cả bộ test. **124/124 qua, giao dịch mẫu bị loại và 20/20 mục còn lại trỏ tới file tạm đã biến mất.** Chỉ riêng `concurrency_stress` cũng tạo đủ 20 mục. Các commit mới còn xóa redo.

Sửa ngay tài liệu và lệnh test. Về lâu dài, các integration test gọi trực tiếp hàm ghi nên dùng thư mục riêng theo tiến trình hoặc tắt history khi không kiểm thử history. Tránh đổi biến môi trường toàn cục giữa các thread đang chạy.

Có thể chạy bộ test hiện tại như sau trong PowerShell. Các biến chỉ được đặt trong tiến trình con.

```powershell
powershell.exe -NoProfile -Command '$env:SYMPATCH_DISABLE_HISTORY=1; $env:SYMPATCH_DISABLE_STATS=1; cargo test --locked --all-targets'
```

## Các thao tác sửa ngoài phạm vi

### 02 · P1 · Xóa một hàm làm đổi giá trị chuỗi ở nơi khác

[patch.rs L1120–1167](src/patch.rs#L1120) · [L1449–1477](src/patch.rs#L1449) · [refactor.rs L82](src/refactor.rs#L82)

Trong Rust, đặt `const S: &str = "a\n\n\nb";` trước `fn f() {}`, với mỗi `\n` ở đây là một xuống dòng thật trong literal. `delete_symbol f` làm chuỗi chỉ còn hai xuống dòng, vẫn trả `syntax_valid=true`. `remove_import` có cùng lỗi. **Đọc mã** cho thấy `move_symbol` dùng lại đường xóa này.

Hai vòng `out.replace` dọn dòng trắng trên toàn file. Chỉ điều chỉnh biên của đoạn bị xóa. Test thêm literal ở cả hai phía và cả LF/CRLF.

### 03 · P1 · Các thao tác import thay đổi cả dữ liệu và thứ tự chạy

[patch.rs L1380](src/patch.rs#L1380) · [L1718–1763](src/patch.rs#L1718) · [refactor.rs L237–361](src/refactor.rs#L237)

| Đầu vào hoặc thao tác đã thử | Kết quả thực tế |
| --- | --- |
| Python có chuỗi ba nháy chứa dòng `import z`, gọi `ensure_import import sys` | `import sys` nằm **trong chuỗi**. Module không được import |
| Python có docstring đầu module, chưa có import | Import được thêm trước docstring, làm mất vai trò `__doc__` |
| Rust có `#[cfg(windows)]`, `use std::thread;`, `use std::fs;` trên ba dòng | `organize_imports` đổi thứ tự hai import, gắn điều kiện Windows sang `fs` |
| Go có `import ("fmt")` cùng dòng | Bộ sắp xếp tìm dòng chỉ chứa `)` đến cuối file, đảo cả hai lệnh `println` bên trong hàm |
| TypeScript có `import "z";` rồi `import "a";` | Thứ tự import có tác dụng phụ bị đảo |
| Rust không có import, cuối file có ba xuống dòng | Mỗi lần organize có thể làm mất một xuống dòng |

Dùng phạm vi khai báo import từ cây cú pháp đã có. Chỉ sắp xếp nhóm xác định được đầy đủ. Giữ nguyên nhóm có attribute, điều kiện, comment gắn với khai báo hoặc import phụ thuộc thứ tự. Với Go, giới hạn xử lý trong node import. Không dựng lại toàn file bằng `lines().join()`.

### 04 · P1 · Phạm vi symbol bao gồm cả dữ liệu bên cạnh

[markup.rs L325–443](src/lang/markup.rs#L325) · [L474–530](src/lang/markup.rs#L474) · [L611–665](src/lang/markup.rs#L611) · [code.rs L520–545](src/lang/code.rs#L520)

Các file dưới đây hợp lệ theo parser của dự án. Trong bảng, `\n` biểu thị xuống dòng.

| File | Cách tái hiện | Điều bị mất |
| --- | --- | --- |
| YAML | `a: 1 # "note\nb: 2\nc: 3` rồi thay `a` bằng `a: 5` | Cả `b` và `c`. Dấu nháy trong comment bị tính là mở chuỗi |
| YAML | `a: 1\n-foo: 2\nb: 3` rồi xóa `a` | Key hợp lệ `-foo` bị coi là phần của `a` |
| TOML | `[a]\nx=1\n["b#1"]\ny=2` rồi thay bảng `a` | Mất bảng `"b#1"`. Bộ tách header cắt từ dấu `#` trong tên |
| Go | `package p\nvar a, b = 1, 2` rồi xóa `a` | Mất cả `b`. Một `var_spec` có thể có nhiều tên |

Trước mắt từ chối sửa declaration có nhiều tên và section có biên chưa chắc chắn. Tách comment theo trạng thái chuỗi. Đối chiếu key/table mà parser đọc được với các section được lập chỉ mục trước khi ghi.

### 05 · P1 · Chèn sai scope, xóa nhầm shebang và comment

[patch.rs L832–853](src/patch.rs#L832) · [L983–1013](src/patch.rs#L983) · [lang/mod.rs L760–810](src/lang/mod.rs#L760)

- `insert_before A::x` trong `impl A { fn x() {} }` đặt hàm mới bên ngoài `impl`. Code luôn chèn ở đầu dòng.
- `insert_inside top` với `class C: pass` tạo dòng thụt vào **trước** class. Công cụ báo hợp lệ.
- Xóa hàm đầu tiên trong Python/Bash có thể xóa luôn shebang. Python mất cả dòng khai báo encoding. Với `fn a() {} // a` ngay trước `fn b() {}`, xóa `b` xóa cả `// a`.

Chỉ lấy đầu dòng khi phần trước symbol toàn khoảng trắng. Với suite một dòng, mở rộng thành khối hoặc từ chối. Tách header cấp file và comment cuối dòng của node trước khỏi metadata của symbol sau.

### 06 · P1 · Tự chỉnh indent có thể làm đổi logic

[hook.rs L1113–1162](src/hook.rs#L1113) · [L1042–1078](src/hook.rs#L1042) · [indent.rs L148–219](src/indent.rs#L148) · [patch.rs L748–786](src/patch.rs#L748)

Với Python trên đĩa có `if flag:\n    one()\ntwo()`, gửi target có cả hai lời gọi trong `if`. Hook coi là cùng đoạn sau khi `trim()` từng dòng và trả `overwrite` đưa `two()` vào điều kiện. Ngoài ra, `replace_body` với `return """a\nb"""` tự thêm bốn dấu cách trước `b` trong giá trị trả về.

Chỉ tự chữa khi độ lệch indent đồng nhất và cấu trúc khối giữ nguyên. Không bỏ qua ranh giới dòng có ý nghĩa. Giữ nguyên nội dung literal nhiều dòng hoặc từ chối tự reindent khi không xác định được biên.

## Giao dịch, undo, redo và xử lý đồng thời

### 07 · P1 · Ghi file dù không tạo được nhật ký phục hồi

[history.rs L208–216](src/history.rs#L208) · [L248–253](src/history.rs#L248) · [merge.rs L392–409](src/merge.rs#L392) · [L516–536](src/merge.rs#L516)

Đặt `SYMPATCH_HISTORY_DIR` trỏ đến một file thường trong sandbox rồi chạy patch. CLI trả mã 0, nội dung trên đĩa đã đổi, không có `undo_id` hay WAL. Cả prepare và commit đều dùng `.ok()` nên lỗi I/O bị xử lý giống như người dùng chủ động tắt history. Các đường ghi của batch, move và rename cũng dùng các hàm này.

Đổi wrapper thành `Result<Option<_>>`. Chỉ cho phép `None` khi chủ động tắt history hoặc không có thay đổi. Nếu prepare lỗi, dừng trước lần ghi đầu. Nếu commit lỗi sau khi đã ghi, giữ WAL và báo rõ trạng thái cùng mã giao dịch để tránh retry mù.

### 08 · P1 · Có thể báo recover thành công giả hoặc làm mất bản ghi khi undo

[history.rs L615–624](src/history.rs#L615) · [L784–792](src/history.rs#L784) · [L870–926](src/history.rs#L870) · [L939–983](src/history.rs#L939)

- Mô phỏng WAL đã ghi hết dữ liệu, tạo thư mục trùng đường dẫn JSON đích để bước promote thất bại. `recover` vẫn trả `promoted_committed`, WAL còn nguyên, không có file undo.
- Cho `history/redo` là file thường. `undo` khôi phục nội dung, trả thành công, xóa bản ghi undo dù ghi redo thất bại.
- **Đọc mã.** Kết quả lấy lock bị bỏ qua. Đọc file dùng `.ok()` nên lỗi đọc có thể bị hiểu là file chưa tồn tại. Undo/redo không có WAL riêng cho trường hợp tiến trình chết giữa chừng.

Chỉ thêm kết quả `recovered` sau khi thao tác thành công. Phân biệt `NotFound` với lỗi I/O. Không xóa bản ghi nguồn trước khi đích được lưu. Khi trạng thái không rõ, báo `manual_intervention_required`.

### 09 · P1 · Rollback của undo có thể để lại một phần thay đổi

[history.rs L524–533](src/history.rs#L524) · [L579–603](src/history.rs#L579) · [L751–761](src/history.rs#L751)

Patch hai file A, B. Di chuyển A ra ngoài và đặt B thành read-only trên Windows. `undo --force` tạo lại A, lỗi ở B, trả `IO_ERROR` và để A tồn tại. Trước lệnh undo, A không tồn tại. Vòng rollback chỉ xử lý snapshot `Some`. Dùng lại logic của redo cho `None` và báo `ROLLBACK_FAILED` nếu không đưa A về trạng thái ban đầu được.

### 10 · P2 · Redo nhiều bước chạy ngược thứ tự

[history.rs L613–622](src/history.rs#L613) · [L650–651](src/history.rs#L650) · [L1032–1033](src/history.rs#L1032)

Trên cùng một file, sửa `1 → 2 → 3`, undo hai lần về `1`, gọi redo mặc định. Nhận `STALE_FILE` vì hệ thống chọn giao dịch `2 → 3` trước. Lý do là tên file vẫn mang thời điểm patch gốc. Sắp redo theo thứ tự **undo gần nhất**, đồng bộ với `redo --list`. Kiểm thử cả undo theo ID, không chỉ đảo chiều sort. Tạm thời chọn ID của bước `1 → 2` bằng `redo --id`, tránh `--force`.

### 11 · P1 · Retry cùng khóa vẫn ghi hai lần hoặc trả kết quả file khác

[merge.rs L372–383](src/merge.rs#L372) · [L450–454](src/merge.rs#L450) · [L472–496](src/merge.rs#L472) · [history.rs L354–412](src/history.rs#L354)

| Ca thử | Kết quả |
| --- | --- |
| Hai tiến trình gửi cùng `insert_after`, cùng file và key, bật kiểm tra Cargo để giữ lock đủ lâu | Cả hai exit 0. File có hai dòng `// once`. Cả hai tra key trước khi lấy lock |
| Gửi cùng key cho `f.rs` rồi `g.rs` | Kết quả lần hai mang đường dẫn `f.rs`, `replayed_idempotent=true`. File `g.rs` vẫn nguyên |
| Chạy lần lượt key `k0` đến `k71`, retry ngay mỗi key sau khi đủ 64 mục | `k71` vừa ghi đã không còn. Tên receipt là hash, bộ dọn sắp theo tên thay vì tuổi |
| Gửi key trong một file của batch, bỏ key cấp batch | Không có receipt cho key đó |

Tra lại key trong vùng lock và lưu dấu vân tay của request gồm loại lệnh, đường dẫn tuyệt đối và tham số. Cùng key khác request phải báo xung đột. Dọn receipt theo tuổi. Chỉ nhận key ở cấp thực sự được hỗ trợ. **Đọc mã** còn có khoảng trống giữa commit và lưu receipt, recovery chưa tái tạo receipt từ WAL.

### 12 · P1 · Kiểm tra phiên bản bị bỏ qua ở một số thao tác

[merge.rs L741–825](src/merge.rs#L741) · [patch.rs L98–106](src/patch.rs#L98) · [L1554–1616](src/patch.rs#L1554)

- Gửi `replace_body f` với hash đúng rồi `delete_symbol f` với hash sai trong một request. Cả hai chạy, file rỗng. `validated_symbols` chỉ nhớ tên, sau đó xóa hash khỏi mọi thao tác. So từng hash với cùng snapshot ban đầu, cho phép lặp lại hash đúng.
- `remove_import` vẫn xóa import khi gửi `base_file_hash` cũ. `ensure_import` nhận cả `fn added() {}`, gửi hai lần với hash cũ sinh hai hàm trùng tên. Thêm rồi xóa cùng import cho kết quả khác xóa rồi thêm. Chỉ bỏ qua drift cho một import đã xác thực và thật sự an toàn. Với remove/organize, yêu cầu đọc lại khi có drift.

### 13 · P1 · Khóa và nhật ký có thể trỏ sai đối tượng

[merge.rs L32–49](src/merge.rs#L32) · [L109–151](src/merge.rs#L109) · [L480–494](src/merge.rs#L480) · [L700–707](src/merge.rs#L700) · [history.rs L342–351](src/history.rs#L342) · [L391–412](src/history.rs#L391)

- Windows với thư mục không phân biệt hoa thường. Batch tạo `first.rs` và `FIRST.rs` khi cả hai chưa tồn tại báo đã tạo hai file. Chỉ còn nội dung thứ hai, undo báo `STALE_FILE`. Chuẩn hóa thư mục cha hiện hữu và so sánh theo quy tắc filesystem. Bước tạo phải từ chối đích vừa xuất hiện sau lúc lập kế hoạch.
- Khi trỏ history vào thư mục chung có 20 file JSON giả lập mang tên đứng trước ID mới, sau một patch chỉ còn 19 file cũ. Một file JSON khác trong `redo/` cũng bị xóa. Lọc đúng định dạng tên và bản ghi sympatch trước khi dọn, dùng thư mục riêng.
- **Đọc mã.** Với symlink, khóa và snapshot dùng đường dẫn đã resolve, còn rename file tạm dùng đường dẫn ban đầu. Có thể thay chính link và khiến undo nhắm vào đích khác. Chọn một chính sách nhất quán, đơn giản nhất là từ chối ghi qua symlink cho đến khi có test.

## Compiler, đổi tên, hook và MCP

### 14 · P1 · Bật verify vẫn commit khi compiler thất bại

[compiler.rs L49–104](src/compiler.rs#L49) · [L153–162](src/compiler.rs#L153) · [merge.rs L409–446](src/merge.rs#L409) · [L573–624](src/merge.rs#L573) · [main.rs L1093–1116](src/main.rs#L1093)

Trên crate Rust tối thiểu không dependency, chuyển `edition = "2021"` thành `"9999"` bằng `replace_lines` với `verify_compiler=true` và đường dẫn tuyệt đối. Patch thành công. `sympatch check --json` sau đó báo **`success=false`, `error_count=0`, exit 0**. Cargo báo lỗi manifest ở stderr. Parser chỉ đọc JSON từ stdout và phía merge chỉ xét danh sách lỗi mới.

Trong một ca riêng, sửa hết E0308 ở hàm A nhưng tạo E0308 khác ở B cùng file. Hai lỗi đều có message `mismatched types`, nên bị coi là một lỗi cũ. Dùng thêm đoạn code tại primary span hoặc symbol chứa lỗi để phân biệt, vẫn bỏ qua dịch dòng đơn thuần.

**Đọc mã.** Nếu lần kiểm tra sau ghi trả `Err` như timeout, toán tử `?` thoát trước rollback. WAL còn ở trạng thái prepared. Nếu tất cả hash khớp bản sau ghi, recover có thể promote bản chưa kiểm chứng.

Phân biệt ba kết quả gồm kiểm tra thành công, có chẩn đoán so sánh được và không kiểm tra được. Nếu baseline không dùng được thì dừng trước ghi. Nếu sau ghi không kiểm tra được thì đi qua cùng đường rollback với lỗi mới. CLI `check` nên truyền mã thất bại cho CI trong khi vẫn in JSON.

### 15 · P1 · Batch chỉ kiểm tra project đầu và xử lý sai đường dẫn

[merge.rs L509–513](src/merge.rs#L509) · [L573–577](src/merge.rs#L573) · [compiler.rs L108–151](src/compiler.rs#L108) · [L211–226](src/compiler.rs#L211)

- Batch gồm hai crate A và B. A hợp lệ, B trả `true` trong hàm khai báo `i32`. Cả hai được commit khi bật verify. Chạy riêng B nhận E0308. Code luôn chọn `req.files[0]`, kể cả khi file đó chỉ dry-run.
- Windows, đứng tại root crate. `check src/lib.rs` tạo working directory rỗng và lỗi 123. `check ./src/lib.rs` và đường dẫn tuyệt đối đều thành công. Đứng trong `src`, `check lib.rs` cũng không tìm được manifest ở cha.
- Đặt `SYMPATCH_COMPILER_CMD=rustc --version` rồi patch file có verify. Lệnh nhận chính đường dẫn file làm thư mục làm việc, lỗi 267.

Chuẩn hóa đường dẫn tuyệt đối trước khi tìm project. Dùng thư mục cho cả lệnh tùy chỉnh. Với nhiều root, phiên bản sửa gọn nhất là từ chối verify trước khi ghi và chỉ rõ các root. Có thể thêm kiểm tra từng root sau.

### 16 · P2 · Hết thời gian nhưng compiler vẫn chạy

[compiler.rs L245–267](src/compiler.rs#L245)

Dùng compiler giả chờ 400 ms rồi tạo một file đánh dấu. `check --timeout-ms 100` trả `TIMEOUT`, sau đó file vẫn được tạo. Thread chờ đang giữ `Child`. Giữ khả năng dừng tiến trình ở luồng quản lý, gọi kill và wait khi hết hạn. Test cần kiểm tra cả tác dụng phụ sau timeout.

### 17 · P1 · Semantic rename có thể đổi nhầm hàm và vượt giới hạn file

[lsp.rs L356–390](src/lsp.rs#L356) · [L471–519](src/lsp.rs#L471) · [L744–805](src/lsp.rs#L744) · [L881–923](src/lsp.rs#L881) · [mcp.rs L912–940](src/mcp.rs#L912)

Đã thử với server LSP giả lập trả tọa độ sau 300 ms, dùng MCP thật qua stdio.

1. Ban đầu dòng 1 là `fn old() {}`. Sau khi server nhận rename, chèn `fn alt() {}` lên đầu file.
2. Server trả range của `old` trên bản ban đầu. Kết quả trên đĩa là `fn new() {}` rồi `fn old() {}`. **Tên bị thay là `alt`.** Khóa chỉ được lấy sau khi có preview. Hash ở bước apply được tính trên nội dung đã thay đổi.
3. Trong ca độc lập đặt `max_files=1`, server trả hai file. Cả hai đều bị ghi.

Kiểm tra lại hash bản đã gửi và version của từng tài liệu có thể đối chiếu dưới lock. Với file thiếu thông tin phiên bản, xác minh vùng thay thế hoặc chỉ trả preview khi không thể xác minh. Áp dụng giới hạn file và phạm vi root trước khi commit.

**Đọc mã.** `documentChanges` bỏ qua thao tác tài nguyên không hỗ trợ. Các tọa độ sai bị ép về giá trị mặc định hoặc cắt theo dòng. Thiếu kiểm tra edit chồng nhau và đường dẫn trùng. Từ chối toàn bộ WorkspaceEdit không thể áp dụng đầy đủ.

### 18 · P1 · Rename cấu trúc bỏ sót file mà vẫn trả thành công

[refs.rs L246–275](src/refs.rs#L246) · [L575–645](src/refs.rs#L575) · [L677–707](src/refs.rs#L677)

Đặt `SYMPATCH_MAX_FILE_BYTES=4096`. File nhỏ khai báo `foo`, file khoảng 4,8 KiB gọi `foo()`. `rename-project` đổi khai báo thành `bar`, giữ nguyên chỗ gọi và trả mã 0, không có số file bỏ qua. Với mặc định, ngưỡng là 512 KiB. Đọc file lỗi và lỗi duyệt thư mục cũng có thể biến mất khỏi báo cáo.

Dùng lại thông tin `completeness`, `files_skipped`, `files_failed` của refs. Dry-run cần liệt kê lý do. Khi ghi nên từ chối phạm vi quét không đầy đủ trừ khi người gọi chủ động chấp nhận.

### 19 · P1 · Hook strict cho qua một số thao tác chưa kiểm tra

[hook.rs L224–259](src/hook.rs#L224) · [L312–325](src/hook.rs#L312) · [L454–456](src/hook.rs#L454) · [L480–575](src/hook.rs#L480) · [L598–611](src/hook.rs#L598)

Trên file Rust được hỗ trợ, bật `SYMPATCH_HOOK_POLICY=strict`. Cả `write_file` với `append=true` thêm dấu `}`, `edit_file` không tìm thấy target, và payload dùng `TargetContent/ReplacementContent` hoặc `ReplacementChunks` đều trả `allow`. Hai dạng payload sau là mẫu thử đầu vào, chưa xác nhận phiên bản IDE đang gửi dạng nào. Khi sửa EOL cho mảng edits, các trường phụ như `startLine` bị mất trong `overwrite`.

Với tool ghi đã nhận diện và đuôi file hỗ trợ, đưa mọi nhánh không thể mô phỏng qua cùng quyết định policy. Với append hãy kiểm tra bản ghép. Giữ nguyên các trường ngoài target/replacement khi chỉnh payload. Thêm fixture theo JSON thực tế của từng tool.

### 20 · P1 · PreToolUse ghi lịch sử trước khi biết thao tác có thành công

[hook.rs L125–142](src/hook.rs#L125) · [L585–597](src/hook.rs#L585) · [history.rs L319–339](src/history.rs#L319)

Chỉ gọi hook cho một edit hợp lệ rồi không thực hiện ghi. `undo --list` đã hiển thị `committed`, còn `undo` trả `STALE_FILE`. Giao dịch dự đoán cũng có thể dọn mất redo thật. Không ghi trực tiếp vào lịch sử committed từ pre-hook. Xác nhận bằng post-hook nếu client hỗ trợ, hoặc chỉ promote bản chờ khi hash sau ghi khớp. Chưa xác nhận thì không được xóa redo.

### 21 · P2 · Hủy MCP khi request đang chạy không có hiệu lực

[mcp.rs L92–161](src/mcp.rs#L92) · [test L453–463](tests/v07_semantic_refactor.rs#L453)

Gửi `notifications/cancelled` sau khi LSP giả đã nhận yêu cầu và trước lúc trả preview. Cả hai file vẫn bị đổi. Vòng đọc stdio chờ `handle_request` xong mới có thể đọc thông báo hủy. Test hiện có gửi hủy **trước** request. Thông báo muộn còn có thể làm hủy request sau tái sử dụng ID.

Tách phần nhận thông báo khỏi một worker thực thi tuần tự. Chỉ đánh dấu ID đang chạy. Kiểm tra cờ trước bước ghi đầu tiên. Khi đã commit một phần, hoàn tất hoặc rollback theo quy tắc giao dịch. Không cần đổi cả dự án sang async.

## Giao diện và kiểm tra cú pháp

### 22 · P1 · Lỗi tên tham số có thể biến yêu cầu xem trước thành ghi thật

[merge.rs L296–314](src/merge.rs#L296) · [mcp.rs L246–275](src/mcp.rs#L246) · [L588–604](src/mcp.rs#L588) · [main.rs L1310–1320](src/main.rs#L1310)

- Gửi `{"path":"f.rs","dryRun":true,"ops":[{"op":"delete_symbol","symbol":"f"}]}` cho cả `apply` và `sympatch_patch`. File một hàm thành file rỗng. Tên đúng là `dry_run`, còn trường lạ bị Serde bỏ qua và mặc định cho phép ghi.
- CLI `patch f.rs --op replace-lines --start-line 1` không truyền content cũng xóa dòng 1. Trong JSON, content là trường bắt buộc.

Từ chối trường lạ trên request thay đổi dữ liệu, bao gồm cả từng op trong batch. Yêu cầu truyền nội dung rõ ràng khi thay dòng, kể cả chuỗi rỗng để xóa. Mô tả các trường bắt buộc của từng op trong MCP. Hiện `ops.items` và `files.items` chỉ nêu kiểu object.

### 23 · P1 · Syntax guard nhận một số file không hợp lệ

[lang/mod.rs L392–405](src/lang/mod.rs#L392) · [patch.rs L407–422](src/patch.rs#L407) · [merge.rs L709–718](src/merge.rs#L709) · [hook.rs L366–378](src/hook.rs#L366)

| Trường hợp | Thực tế | Sửa tối thiểu |
| --- | --- | --- |
| Python xóa method duy nhất, còn `class C:`. Hoặc thay body bằng `# TODO` | `syntax_valid=true`, Python `compile()` báo thiếu khối thụt dòng | Phát hiện suite rỗng hoặc chỉ có comment khi sửa, từ chối hoặc thêm `pass` theo quy ước rõ ràng |
| JSON thường thành rỗng, hai object liên tiếp hoặc chứa comment | Cả ba được ghi và báo hợp lệ | Dùng `serde_json` đã có để kiểm tra một tài liệu JSON chuẩn, giữ Tree-sitter để lập chỉ mục |
| Tạo `tsconfig.new.json` có dấu phẩy cuối, so với sửa `tsconfig.json` có cùng nội dung | Create qua, patch báo `SYNTAX_ERROR_INTRODUCED`. Đuôi `.jsonc` riêng báo unsupported | Dùng chung một quyết định cho create, sửa, hook, rename và tài liệu |

**Đọc mã.** Hook write chặn mọi lỗi trong file sau ghi. Hook edit và patch so sánh lỗi trước/sau. Nếu giữ khác biệt này, cần công bố để agent chọn đúng công cụ. Với chẩn đoán Tree-sitter, [L426–433](src/lang/mod.rs#L426) chỉ lấy 120 ký tự đầu dòng để tạo khóa so sánh. Hai lỗi khác nhau ở cuối dòng dài có thể bị gộp.

### 24 · P1 · LSP có thể đổi nhầm file do chuyển URI sai

[lsp.rs L146–186](src/lsp.rs#L146) · [L308–339](src/lsp.rs#L308) · [refs.rs L528–545](src/refs.rs#L528)

Trong cùng thư mục tạm có `a%20b.rs` chứa `fn old()` và `a b.rs` chứa `fn xyz()`. Server giả trả chính URI mà client gửi. Yêu cầu rename trên file có ký tự phần trăm giữ nguyên `old` nhưng đổi `xyz` ở file còn lại thành `new`. Bộ mã hóa không escape `%`, bộ giải mã lại đổi `%20` thành dấu cách.

Dùng hàm chuyển đổi file URI chuẩn, kiểm thử hai chiều với `%`, `#`, dấu cách và Unicode. Xác thực đường dẫn đích trước ghi. Cột refs cấu trúc tính bằng byte UTF-8, còn LSP mặc định dùng UTF-16. Với `é` trước chỗ gọi, refs trả 23 trong khi cột UTF-16 là 22. Ghi rõ đơn vị hoặc chuyển đổi ở biên.

**Đọc mã.** Client phân biệt phản hồi dựa vào ID trước khi xem `method`. Yêu cầu từ server có thể trùng ID với yêu cầu đang đợi. Phân biệt hai chiều và trả lời request từ server, kể cả lỗi method không hỗ trợ.

## Độ chính xác của kết quả

### 25 · P2 · Một số symbol do outline trả về không dùng lại được

[lang/mod.rs L579–627](src/lang/mod.rs#L579) · [refactor.rs L80–89](src/refactor.rs#L80) · [patch.rs L278–293](src/patch.rs#L278) · [markup.rs L672–704](src/lang/markup.rs#L672)

| Thử nghiệm | Kết quả | Hướng sửa |
| --- | --- | --- |
| HTML `<div id="123">hi</div>` | Outline trả `div#123`, thao tác theo đúng tên này báo không tìm thấy | Thử tên đầy đủ trước khi tách hậu tố ordinal |
| Hai khai báo `x`, gọi `move-symbol ... x#1` | Read đúng bản thứ hai, bước delete báo `AMBIGUOUS_SYMBOL` vì chỉ truyền lại `x` | Giữ query hoặc ordinal đã giải quyết |
| Rust dòng 1 là `#[inline]`, dòng 2 là hàm, `read --no-leading` | Source chỉ có dòng 2, metadata vẫn báo 1–2 | Trả số dòng theo đoạn thật và giữ biên symbol riêng |
| Markdown có dòng thụt bốn dấu cách `    # sample` | Nhận code block là heading, làm lệch phạm vi section kế tiếp | Kiểm tra mức indent trước khi trim |

**Đọc mã.** [main.rs L462–487](src/main.rs#L462) và [mcp.rs L701–731](src/mcp.rs#L701) đọc lại file cho từng symbol nhưng dùng hash của kết quả đầu ở cấp ngoài. Đọc một lần cho cả request để tránh ghép hai phiên bản khi có ghi đồng thời.

### 26 · P2 · Context vượt ngân sách, impact gắn nhầm định nghĩa

[impact.rs L93–149](src/impact.rs#L93) · [L175–260](src/impact.rs#L175)

- Với `use std::fs;` và `fn f() { f(); }`, `--max-bytes 1` vẫn trả `total_bytes=28`. Ngân sách chỉ chặn caller thêm vào. Nếu target đã vượt, trả lỗi kèm số byte tối thiểu hoặc báo rõ vượt ngân sách. Nêu đơn vị đo là nội dung hay toàn bộ JSON.
- Cùng ví dụ, impact trả hai định nghĩa và không có caller. Cả hai hit đều thấy chuỗi `fn f` trên cùng dòng. Phân loại theo node tên declaration.
- Windows, truy vấn `context src src/aa.rs f` cho file chỉ chứa `fn f() {}` vẫn liệt kê chính nó làm caller do `src/aa.rs` và `src\aa.rs` khác chuỗi. Dùng cùng dạng đường dẫn để loại trùng.
- **Đọc mã.** Impact chỉ xử lý trang đầu nhưng không trả đầy đủ trạng thái cắt/lỗi của refs. Context chỉ xét tối đa 200 hit. Số caller bị bỏ qua có thể thấp hơn thực tế.

### 27 · P2 · Báo cáo import, diff và bảng hỗ trợ còn sai lệch

[refactor.rs L398–415](src/refactor.rs#L398) · [L591–606](src/refactor.rs#L591) · [diff.rs L127–154](src/diff.rs#L127) · [L240–281](src/diff.rs#L240) · [refs.rs L726–740](src/refs.rs#L726) · [CAPABILITY_MATRIX.md](CAPABILITY_MATRIX.md)

- Go không có import nhưng có dòng `return "hello"`. `unused-imports` báo binding `return` không dùng. Đổi `"fmt"` thành `"io"` trong nhóm import nhiều dòng, diff báo không thêm/bớt import nào. Dùng chung node import với mục 03.
- Đổi hai hàm rỗng `a,b` thành `c,d`. Diff ghép `a → c`, `b → d` dù hoán đổi cũng hợp lệ. Chỉ kết luận rename khi ghép duy nhất, còn lại đánh dấu không chắc chắn.
- Bash có hàm `foo` và lời gọi `foo`, HTML có `id="foo"`, JSON có key `"foo"`. Outline thấy cả ba, refs và rename-project cho `foo` đều trả 0 trên các mẫu này. Nêu rõ loại node hỗ trợ theo từng ngôn ngữ. Không mở rộng rename sang mọi string.
- Go interface `type A interface { Foo() }` không insert_inside được, replace_body sinh lỗi. TypeScript arrow dạng biểu thức không có body dạng block nên replace_body bị từ chối. JSON object lại cho replace_signature dù bảng ghi unsupported. Thay nhãn “Full” bằng các trường hợp đã có test.

## Hiệu năng, quan sát và độ tin cậy của test

### 28 · P3 · Phân trang refs vẫn làm nhiều việc theo toàn bộ kết quả

[refs.rs L168–187](src/refs.rs#L168) · [L521–548](src/refs.rs#L521) · [L710–715](src/refs.rs#L710)

Đo nhanh binary release, file Rust sinh theo mẫu `fn f0() { ping(); }`, mỗi dòng một hàm khác tên. Lệnh `refs scale.rs ping --max-results 1 --json`. Trung vị ba lần, có cả thời gian mở CLI. Đây là số đo so sánh trên cùng máy.

| Hàm / hit | Kích thước | Hit trả về | Thời gian |
| ---: | ---: | ---: | ---: |
| 1.000 | 21.890 B | 1 | 20,2 ms |
| 2.000 | 44.890 B | 1 | 46,2 ms |
| 4.000 | 90.890 B | 1 | 133,6 ms |
| 8.000 | 182.890 B | 1 | 416,6 ms |

Mỗi hit tìm dòng lại từ đầu qua `lines().nth()` và duyệt toàn bộ symbol để tìm phạm vi bao quanh. Toàn bộ snippet được dựng trước khi cắt trang. Vẫn đếm đủ hit nhưng để phần dựng snippet và tìm symbol đến khi đã biết trang cần trả. Lập chỉ mục dòng một lần cho mỗi file.

**Đọc mã.** [diff.rs L129–138](src/diff.rs#L129) tính lại hash body trong hai vòng lặp. Chỉ cần tính một lần cho mỗi symbol chưa ghép rồi nhóm theo kind và hash.

### 29 · P3 · Giới hạn bộ nhớ và ý nghĩa telemetry cần rõ hơn

[cache.rs L83–87](src/cache.rs#L83) · [merge.rs L27–30](src/merge.rs#L27) · [stats.rs L214–248](src/stats.rs#L214) · [mcp.rs L802–824](src/mcp.rs#L802)

- **Đọc mã.** Cache khống chế 128 mục và 16 MiB **ước tính**. Cách tính cố định thêm 96 byte mỗi symbol không tính theo độ dài thực của tên, qualified name và signature. Bảng mutex đường dẫn giữ mọi path đã dùng suốt vòng đời MCP. Đo lại với nhiều path khác nhau trước khi quyết định dọn định kỳ.
- Sau một outline rồi `sympatch_stats(reset=true)`, latency outline vẫn có một mẫu và cache vẫn có một miss. Ghi rõ reset chỉ áp dụng cho bộ đếm trên đĩa hay thêm tùy chọn reset các số liệu trong tiến trình.
- **Đọc mã.** MCP tính số byte outline bằng JSON gọn nhưng gửi JSON định dạng đẹp. Read chỉ đếm source. Đặt tên chỉ số theo dữ liệu thực sự đo, nhất là khi dùng để công bố tiết kiệm context.

### 30 · P3 · Benchmark và test chưa chứng minh hết các cam kết

[benchmark.ps1 L40–68](scripts/benchmark.ps1#L40) · [L83–90](scripts/benchmark.ps1#L83) · [nightly.yml L135–156](.github/workflows/nightly.yml#L135) · [L215–228](.github/workflows/nightly.yml#L215) · [README L25–34](README.md#L25)

- Target của bài đo hook không còn có trong [hash.rs L2–5](src/hash.rs#L2). Thay replacement bằng cú pháp hỏng vẫn nhận `allow`. Script chỉ kiểm tra MCP có dòng trả về, không kiểm tra lỗi giao thức hoặc `isError`. Nên kiểm tra đầu ra mẫu trước vòng đo và kiểm tra exit code của CLI.
- **Đọc mã.** Nightly lấy phần tử đầu tiên của outline, không xét file rỗng hoặc tên trùng. Công thức tiết kiệm dùng riêng read. Muốn so với luồng outline + read trong README thì phải cộng cả hai và ghi rõ mẫu đo.
- **Đọc mã.** [parse_source_incremental](src/lang/mod.rs#L345) có property test nhưng chưa được gọi trong luồng patch. Có thể mô tả đúng đây là API thư viện, chưa cần tối ưu lại engine.
- MCP echo cả `protocolVersion="not-a-version"` ở [mcp.rs L164–172](src/mcp.rs#L164). Chỉ chọn phiên bản thực sự hỗ trợ. Kiểm thử cùng client thực trước khi mở rộng cam kết tương thích.

## Phạm vi và kết quả kiểm tra

Đã rà 22 file Rust trong `src/`, đối chiếu 12 file integration test, unit test, manifest/lockfile, README, bảng tính năng, script benchmark và ba workflow. Các test bổ sung chạy trên dữ liệu tạm, không dùng lịch sử cá nhân. Bản audit giữ nguyên mã ứng dụng và test hiện có.

| Kiểm tra | Kết quả |
| --- | --- |
| `cargo fmt --all --check` | Qua |
| `cargo clippy --all-targets --locked --offline -- -D warnings` | Qua |
| `cargo build --release --locked --offline` | Qua |
| `cargo test --all-targets --locked --offline --no-fail-fast`, cấu hình CI | 124 qua, 0 lỗi |
| Chạy lại với history bật và thư mục riêng có giao dịch mẫu | 124 qua, 0 lỗi. Mất giao dịch mẫu như mục 01 |
| Compiler, MCP và hook | Cargo thật trên crate tạm, MCP stdio thật, Python `compile()`, LSP và lệnh timeout giả lập |

Chưa chạy Linux/macOS, language server thực, TypeScript/Go compiler thực, coverage, mutation testing hoặc toàn bộ nightly CI. Không đo khả năng chịu mất điện của filesystem. Các kết quả Windows và server giả chỉ khẳng định hành vi của các ca đã nêu.

## Test hồi quy nên thêm trước

1. Trong [logic_invariants.rs](tests/logic_invariants.rs), so byte ngoài vùng sửa với literal nhiều dòng, shebang, `#[cfg]` và Go import một dòng. Trong [languages.rs](tests/languages.rs) thêm YAML, TOML và Go nhiều tên ở mục 04.
2. Trong [crash_recovery.rs](tests/crash_recovery.rs), ép lỗi prepare, promote, lưu redo và rollback có file ban đầu vắng mặt. Kiểm tra cả nội dung đĩa lẫn trạng thái journal.
3. Trong [property_differential.rs](tests/property_differential.rs), mở rộng một vòng undo/redo thành chuỗi ít nhất hai bước. Trong [concurrency_stress.rs](tests/concurrency_stress.rs), chạy hai retry trên cùng key và kiểm tra số lần ghi.
4. Trong [v07_semantic_refactor.rs](tests/v07_semantic_refactor.rs), thêm crate thứ hai, Cargo lỗi manifest, hủy trong lúc đang chờ LSP và file thay đổi sau didOpen. Dùng tín hiệu server đã nhận request để đồng bộ test.
5. Trong [e2e_cli_mcp.rs](tests/e2e_cli_mcp.rs), kiểm tra trường sai chính tả, `dry_run`, URI chứa dấu phần trăm và exit code của `check`. Kiểm tra byte thật trên đĩa kể cả khi response báo thành công.

Đủ dùng các bộ test hiện có. Ưu tiên chặn ghi sai trước, rồi dùng lại các đoạn xử lý rollback và import đã kiểm thử. Chưa cần thêm dịch vụ, cơ sở dữ liệu hay framework chạy nền.
