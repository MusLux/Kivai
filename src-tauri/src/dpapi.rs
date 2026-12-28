//! Windows DPAPI 薄封装，用来加密存 API Key。
//!
//! 为什么值得这么做：加密用的密钥由 Windows 从**当前登录账户**派生（用户登录密码
//! 派生出来的主密钥），我们既不生成也不保存密钥。所以数据库文件被拷到别的机器、
//! 别的账户，或者误传到网盘，拿到的都只是一堆解不开的字节。
//!
//! 这里直接调 Win32 的 `CryptProtectData` / `CryptUnprotectData`，没有额外依赖。
//! `CRYPTPROTECT_UI_FORBIDDEN` 表示不弹任何 UI（后台线程调用必须加这个标志）。

use crate::error::{KivaiError, Result};
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN,
};

fn as_blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut u8,
    }
}

/// 把 Win32 分配的输出缓冲区拷进 `Vec` 后释放，避免泄漏。
///
/// # Safety
/// `out.pbData` 必须是 Win32 用 `LocalAlloc` 分配出来的缓冲区。
unsafe fn take_blob(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
    if out.pbData.is_null() {
        return Vec::new();
    }
    // SAFETY: 调用方保证 pbData 指向 cbData 字节的有效内存
    let v = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) }.to_vec();
    // SAFETY: pbData 由 Win32 分配，必须用 LocalFree 归还
    unsafe { LocalFree(out.pbData as *mut core::ffi::c_void) };
    v
}

/// 明文 → DPAPI 密文
pub fn protect(plain: &str) -> Result<Vec<u8>> {
    if plain.is_empty() {
        return Ok(Vec::new());
    }
    let mut input = as_blob(plain.as_bytes());
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };

    // SAFETY: input / output 都是本栈帧上有效的结构体，走完调用即取走结果
    let ok = unsafe {
        CryptProtectData(
            &mut input,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };

    if ok == 0 {
        return Err(KivaiError::Msg(format!(
            "加密 API Key 失败（Win32 错误 {}）",
            std::io::Error::last_os_error()
        )));
    }
    // SAFETY: 上面的调用成功时 output 必然是 LocalAlloc 分配的
    Ok(unsafe { take_blob(output) })
}

/// DPAPI 密文 → 明文
pub fn unprotect(blob: &[u8]) -> Result<String> {
    if blob.is_empty() {
        return Ok(String::new());
    }
    let mut input = as_blob(blob);
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };

    // SAFETY: 同 protect
    let ok = unsafe {
        CryptUnprotectData(
            &mut input,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };

    if ok == 0 {
        return Err(KivaiError::Msg(
            "解密 API Key 失败：这份密文不是当前 Windows 账户加密的（数据库被换过机器或账户？）。\
             请到设置里重新填一次 Key。"
                .into(),
        ));
    }
    // SAFETY: 同 protect
    let bytes = unsafe { take_blob(output) };
    String::from_utf8(bytes).map_err(|_| KivaiError::Msg("解密出来的内容不是合法文本".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let secret = "sk-test-1234567890";
        let enc = protect(secret).expect("加密应当成功");
        assert_ne!(enc, secret.as_bytes(), "密文不该等于明文");
        let dec = unprotect(&enc).expect("解密应当成功");
        assert_eq!(dec, secret);
    }

    #[test]
    fn empty_is_empty() {
        assert!(protect("").unwrap().is_empty());
        assert_eq!(unprotect(&[]).unwrap(), "");
    }
}
