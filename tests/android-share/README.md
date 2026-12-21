# Android 多文件分享真机回归

使用独立设备或测试用户，构建时设置 RUSTSYNC_ISOLATED_TEST=1，安装 debug 包 org.rustsync.mobile.test，创建应用内仓库 M。指定 ANDROID_SERIAL，确保 PATH 包含 JDK、Android SDK build-tools 和 adb。以下命令在空临时目录执行，先将本目录中的 Java 和 XML 文件复制过去。

```powershell
$jar = "$env:ANDROID_HOME\platforms\android-36\android.jar"
javac --release 11 -cp $jar Send.java
d8.bat --min-api 29 --lib $jar Send.class
aapt package -f -M AndroidManifest.xml -I $jar -F fixture.apk
aapt add fixture.apk classes.dex
keytool -genkeypair -keystore local.jks -alias fixture -keyalg RSA -storepass test15pass -dname CN=fixture -validity 2
apksigner.bat sign --ks local.jks --ks-pass pass:test15pass fixture.apk
adb install fixture.apk
adb shell am start -n org.rustsync.fixture15/.Send
```

确认弹窗显示两个文件，选中 M 的根目录并确认导入。应显示已添加两个文件，执行下列命令校验实际内容。

```powershell
foreach ($i in 1,2) {
  $data = adb shell run-as org.rustsync.mobile.test cat Sync/M/rustsync-fixture15-$i.txt
  if ($data -cne "test-file-$i") { throw "文件 $i 内容不匹配" }
}
adb logcat -d -s Fixture15:I
```

按本次日志记录的两个 URI 核对文件名后用 adb shell content delete --uri 分别清理测试文件，再卸载本次安装的 org.rustsync.fixture15 和 org.rustsync.mobile.test。
