//! HDR 输出只在目标屏启用时创建 FP16 资源，SDR 路径不执行着色器。
use windows::{
    core::{s, Error, Result, PCSTR},
    Win32::{
        Devices::Display::*,
        Foundation::E_FAIL,
        Graphics::{Direct3D::Fxc::D3DCompile, Direct3D11::*, Dxgi::Common::*},
    },
};

/// 返回该显示目标的 SDR 参考白，单位为 scRGB 中的 80 尼特。
pub(super) unsafe fn white(device: &[u16; 32]) -> Result<u32> {
    let (mut n, mut m) = (0, 0);
    GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut n, &mut m).ok()?;
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); n as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); m as usize];
    QueryDisplayConfig(
        QDC_ONLY_ACTIVE_PATHS,
        &mut n,
        paths.as_mut_ptr(),
        &mut m,
        modes.as_mut_ptr(),
        None,
    )
    .ok()?;
    let name = |a: &[u16]| {
        a.iter()
            .copied()
            .take_while(|c| *c != 0)
            .collect::<Vec<_>>()
    };
    for p in &paths[..n as usize] {
        let mut src = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
        src.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            size: std::mem::size_of_val(&src) as u32,
            id: p.sourceInfo.id,
            adapterId: p.sourceInfo.adapterId,
        };
        if DisplayConfigGetDeviceInfo(&mut src.header) != 0
            || name(&src.viewGdiDeviceName) != name(device)
        {
            continue;
        }
        let mut target = DISPLAYCONFIG_SDR_WHITE_LEVEL::default();
        target.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
            size: std::mem::size_of_val(&target) as u32,
            id: p.targetInfo.id,
            adapterId: p.targetInfo.adapterId,
        };
        if DisplayConfigGetDeviceInfo(&mut target.header) == 0 && target.SDRWhiteLevel > 0 {
            return Ok(target.SDRWhiteLevel);
        }
    }
    Err(Error::new(
        E_FAIL,
        "无法读取目标 HDR 屏的 SDR 白点，请切换到 SDR 后重试",
    ))
}

pub(super) struct Map {
    pub white: u32,
    input: ID3D11Texture2D,
    output: ID3D11Texture2D,
    read: ID3D11ShaderResourceView,
    write: ID3D11UnorderedAccessView,
    shader: ID3D11ComputeShader,
}
impl Map {
    pub unsafe fn new(dev: &ID3D11Device, w: u32, h: u32, white: u32) -> Result<Self> {
        let texture = |format, flags| -> Result<ID3D11Texture2D> {
            let mut t = None;
            dev.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: format,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    BindFlags: flags,
                    ..Default::default()
                },
                None,
                Some(&mut t),
            )?;
            Ok(t.unwrap())
        };
        let input = texture(
            DXGI_FORMAT_R16G16B16A16_FLOAT,
            D3D11_BIND_SHADER_RESOURCE.0 as u32,
        )?;
        let output = texture(
            DXGI_FORMAT_B8G8R8A8_UNORM,
            D3D11_BIND_UNORDERED_ACCESS.0 as u32,
        )?;
        let (mut read, mut write) = (None, None);
        dev.CreateShaderResourceView(&input, None, Some(&mut read))?;
        dev.CreateUnorderedAccessView(&output, None, Some(&mut write))?;
        // scRGB 使用 709 原色。让中灰保持线性，压缩超出 0.8 的高光，按相同比例缩放各通道。
        let code = r#"
Texture2D<float4> src : register(t0);
RWTexture2D<float4> dst : register(u0);
[numthreads(8,8,1)]
void main(uint3 pos:SV_DispatchThreadID) {
    uint w,h;
    src.GetDimensions(w,h);
    if(pos.x>=w || pos.y>=h) return;
    float3 c=max(src[pos.xy].rgb * (1000.0/REFERENCE_WHITE),0.0);
    float peak=max(c.r,max(c.g,c.b));
    if(peak>0.8) c*=(1.0-0.04/(peak-0.6))/peak;
    float3 rgb=lerp(12.92*c,1.055*pow(c,1.0/2.4)-0.055,step(0.0031308,c));
    dst[pos.xy]=float4(saturate(rgb),1.0);
}"#
        .replace("REFERENCE_WHITE", &white.to_string());
        let (mut blob, mut shader) = (None, None);
        D3DCompile(
            code.as_ptr().cast(),
            code.len(),
            PCSTR::null(),
            None,
            None,
            s!("main"),
            s!("cs_5_0"),
            0,
            0,
            &mut blob,
            None,
        )?;
        let blob = blob.unwrap();
        let bytes =
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        dev.CreateComputeShader(bytes, None, Some(&mut shader))?;
        Ok(Self {
            white,
            input,
            output,
            read: read.unwrap(),
            write: write.unwrap(),
            shader: shader.unwrap(),
        })
    }
    pub unsafe fn draw(
        &self,
        ctx: &ID3D11DeviceContext,
        src: &ID3D11Texture2D,
        area: &D3D11_BOX,
        dst: &ID3D11Texture2D,
    ) {
        ctx.CopySubresourceRegion(&self.input, 0, 0, 0, 0, src, 0, Some(area));
        ctx.CSSetShader(&self.shader, None);
        ctx.CSSetShaderResources(0, Some(&[Some(self.read.clone())]));
        ctx.CSSetUnorderedAccessViews(0, 1, Some(&Some(self.write.clone())), None);
        ctx.Dispatch(
            (area.right - area.left).div_ceil(8),
            (area.bottom - area.top).div_ceil(8),
            1,
        );
        ctx.CSSetShaderResources(0, Some(&[None]));
        ctx.CSSetUnorderedAccessViews(0, 1, Some(&None), None);
        ctx.CSSetShader(None, None);
        ctx.CopyResource(dst, &self.output);
    }
}
