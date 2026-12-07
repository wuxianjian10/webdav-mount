//! 界面 XAML。
//!
//! ## 为什么用字符串 + `XamlReader::Load`
//!
//! Rust 侧没有 WinUI 的编译期 XAML 支持，而 `naui-winui3` 也不提供声明式构建。
//! 运行时解析 XAML 字符串是这里唯一可行的方式。
//!
//! 好处是：XAML 里可以用**任何** WinUI 特性（`ThemeResource`、`Style`、
//! `SymbolIcon`、`NavigationView`……），不受 Rust 投影覆盖范围的限制——
//! 投影只影响我们从 Rust 侧**读写**的那些属性。
//!
//! ## 命名约定
//!
//! 所有需要在 Rust 侧访问的元素都带 `x:Name`，并以类型后缀结尾
//! （`NameBox`、`MountButton`、`PageMount`），这样 `FindName` 之后的
//! `cast::<T>()` 一眼能看出该转成什么类型。
//!
//! ## 布局
//!
//! ```text
//! Row0  标题栏（可拖动）
//! Row1  NavigationView：左侧导航 + 右侧页面区
//!       Pages 网格里放 5 个页面，同一时刻只有一个 Visible
//! Row2  状态栏
//! ```

/// 整个窗口的 XAML。
pub const SHELL: &str = r##"
<Grid x:Name="Root"
      xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
      xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
      RowDefinitions="Auto,*,Auto">

  <!-- ================= 标题栏 ================= -->
  <Grid x:Name="TitleBar" Grid.Row="0" Height="44" Padding="18,0">
    <StackPanel Orientation="Horizontal" VerticalAlignment="Center" Spacing="12">
      <TextBlock Text="WebDAV Mount" FontSize="15" FontWeight="SemiBold" VerticalAlignment="Center"/>
      <TextBlock x:Name="TitleState" Text="未挂载" FontSize="12" Opacity="0.65" VerticalAlignment="Center"/>
    </StackPanel>
  </Grid>

  <!-- ================= 主体 ================= -->
  <NavigationView x:Name="Nav" Grid.Row="1"
                  Background="Transparent"
                  PaneDisplayMode="Left" OpenPaneLength="196"
                  IsBackButtonVisible="Collapsed" IsSettingsVisible="False"
                  IsTitleBarAutoPaddingEnabled="False"
                  SelectionFollowsFocus="Disabled">
    <NavigationView.MenuItems>
      <NavigationViewItem Content="挂载点">
        <NavigationViewItem.Icon><SymbolIcon Symbol="Folder"/></NavigationViewItem.Icon>
      </NavigationViewItem>
      <NavigationViewItem Content="缓存与传输">
        <NavigationViewItem.Icon><SymbolIcon Symbol="Sync"/></NavigationViewItem.Icon>
      </NavigationViewItem>
      <NavigationViewItem Content="运行状态">
        <NavigationViewItem.Icon><SymbolIcon Symbol="List"/></NavigationViewItem.Icon>
      </NavigationViewItem>
      <NavigationViewItem Content="日志">
        <NavigationViewItem.Icon><SymbolIcon Symbol="Document"/></NavigationViewItem.Icon>
      </NavigationViewItem>
      <NavigationViewItem Content="设置">
        <NavigationViewItem.Icon><SymbolIcon Symbol="Setting"/></NavigationViewItem.Icon>
      </NavigationViewItem>
    </NavigationView.MenuItems>

    <Grid x:Name="Pages">

      <!-- ============ 页面 1：挂载点 ============ -->
      <Grid x:Name="PageMount" Margin="24,16,24,16" ColumnDefinitions="240,*">

        <!-- 左：列表 -->
        <Grid Grid.Column="0" RowDefinitions="Auto,*,Auto" Margin="0,0,20,0">
          <TextBlock Grid.Row="0" Text="挂载点" FontSize="18" FontWeight="SemiBold" Margin="0,0,0,12"/>
          <ScrollViewer Grid.Row="1" VerticalScrollBarVisibility="Auto" HorizontalScrollBarVisibility="Disabled">
            <StackPanel x:Name="ProfileList" Spacing="4"/>
          </ScrollViewer>
          <StackPanel Grid.Row="2" Orientation="Horizontal" Spacing="8" Margin="0,12,0,0">
            <Button x:Name="AddProfileButton" Content="新增"/>
            <Button x:Name="RemoveProfileButton" Content="删除"/>
          </StackPanel>
        </Grid>

        <!-- 右：编辑表单 -->
        <ScrollViewer x:Name="MountScroll" Grid.Column="1"
                      VerticalScrollBarVisibility="Auto" HorizontalScrollBarVisibility="Disabled">
          <StackPanel Spacing="16" MaxWidth="720" HorizontalAlignment="Left">

            <InfoBar x:Name="MountMsgBar" IsOpen="False" Severity="Informational" IsClosable="True"/>

            <Border Background="{ThemeResource CardBackgroundFillColorDefaultBrush}"
                    BorderBrush="{ThemeResource CardStrokeColorDefaultBrush}"
                    BorderThickness="1" CornerRadius="8" Padding="18">
              <StackPanel Spacing="14">
                <TextBlock Text="连接" FontSize="16" FontWeight="SemiBold"/>

                <StackPanel Spacing="6">
                  <TextBlock Text="名称" FontSize="12" Opacity="0.75"/>
                  <TextBox x:Name="NameBox" PlaceholderText="例如：家里的 NAS"/>
                </StackPanel>

                <StackPanel Spacing="6">
                  <TextBlock Text="WebDAV 地址" FontSize="12" Opacity="0.75"/>
                  <TextBox x:Name="UrlBox" PlaceholderText="http://192.0.2.10:5244/dav"/>
                </StackPanel>

                <Grid ColumnDefinitions="*,*,*">
                  <StackPanel Grid.Column="0" Spacing="6" Margin="0,0,10,0">
                    <TextBlock Text="认证方式" FontSize="12" Opacity="0.75"/>
                    <ComboBox x:Name="AuthBox" HorizontalAlignment="Stretch">
                      <ComboBoxItem Content="Basic"/>
                      <ComboBoxItem Content="Digest"/>
                      <ComboBoxItem Content="无"/>
                    </ComboBox>
                  </StackPanel>
                  <StackPanel Grid.Column="1" Spacing="6" Margin="0,0,10,0">
                    <TextBlock Text="用户名" FontSize="12" Opacity="0.75"/>
                    <TextBox x:Name="UserBox" PlaceholderText="留空表示匿名"/>
                  </StackPanel>
                  <StackPanel Grid.Column="2" Spacing="6">
                    <TextBlock Text="密码" FontSize="12" Opacity="0.75"/>
                    <PasswordBox x:Name="PassBox" PlaceholderText="未设置"/>
                  </StackPanel>
                </Grid>
                <TextBlock x:Name="PassHint" Text="" FontSize="12" Opacity="0.7" TextWrapping="Wrap"/>

                <Grid ColumnDefinitions="200,*">
                  <StackPanel Grid.Column="0" Spacing="6" Margin="0,0,10,0">
                    <TextBlock Text="盘符" FontSize="12" Opacity="0.75"/>
                    <ComboBox x:Name="LetterBox" HorizontalAlignment="Stretch"/>
                  </StackPanel>
                  <StackPanel Grid.Column="1" Spacing="6" VerticalAlignment="Bottom">
                    <TextBlock x:Name="LetterHint" Text="" FontSize="12" Opacity="0.7" TextWrapping="Wrap"/>
                  </StackPanel>
                </Grid>

                <StackPanel Spacing="2">
                  <ToggleSwitch x:Name="ReadOnlyBox" Header="只读挂载" OnContent="开" OffContent="关"/>
                  <TextBlock Text="关闭后允许在资源管理器里新建、修改、删除远端文件。" FontSize="12" Opacity="0.65" TextWrapping="Wrap"/>
                </StackPanel>

                <StackPanel Spacing="2">
                  <ToggleSwitch x:Name="AutoMountBox" Header="开机后自动挂载" OnContent="开" OffContent="关"/>
                  <TextBlock Text="需要先在「设置」里开启开机自启。" FontSize="12" Opacity="0.65" TextWrapping="Wrap"/>
                </StackPanel>
              </StackPanel>
            </Border>

            <Border Background="{ThemeResource CardBackgroundFillColorDefaultBrush}"
                    BorderBrush="{ThemeResource CardStrokeColorDefaultBrush}"
                    BorderThickness="1" CornerRadius="8" Padding="18">
              <StackPanel Spacing="12">
                <TextBlock Text="操作" FontSize="16" FontWeight="SemiBold"/>
                <StackPanel Orientation="Horizontal" Spacing="10">
                  <Button x:Name="TestButton" Content="测试连接"/>
                  <Button x:Name="SaveButton" Content="保存配置"/>
                  <Button x:Name="MountButton" Content="挂载" Style="{ThemeResource AccentButtonStyle}"/>
                  <Button x:Name="UnmountButton" Content="卸载"/>
                </StackPanel>
                <ProgressRing x:Name="MountBusy" IsActive="False" Width="20" Height="20" HorizontalAlignment="Left"/>
                <TextBlock x:Name="MountStateText" Text="" FontSize="12" Opacity="0.8" TextWrapping="Wrap"/>
              </StackPanel>
            </Border>

          </StackPanel>
        </ScrollViewer>
      </Grid>

      <!-- ============ 页面 2：缓存与传输 ============ -->
      <ScrollViewer x:Name="PageCache" Visibility="Collapsed" Margin="24,16,24,16"
                    VerticalScrollBarVisibility="Auto" HorizontalScrollBarVisibility="Disabled">
        <StackPanel Spacing="16" MaxWidth="760" HorizontalAlignment="Left">

          <InfoBar x:Name="CacheMsgBar" IsOpen="False" Severity="Informational" IsClosable="True"/>

          <Border Background="{ThemeResource CardBackgroundFillColorDefaultBrush}"
                  BorderBrush="{ThemeResource CardStrokeColorDefaultBrush}"
                  BorderThickness="1" CornerRadius="8" Padding="18">
            <StackPanel Spacing="14">
              <TextBlock Text="读缓存" FontSize="16" FontWeight="SemiBold"/>

              <StackPanel Spacing="6">
                <TextBlock Text="缓存目录" FontSize="12" Opacity="0.75"/>
                <Grid ColumnDefinitions="*,Auto">
                  <TextBox x:Name="CacheDirBox" Grid.Column="0" PlaceholderText="留空使用默认目录" Margin="0,0,8,0"/>
                  <Button x:Name="BrowseCacheButton" Grid.Column="1" Content="浏览…"/>
                </Grid>
                <TextBlock x:Name="CacheDirHint" Text="" FontSize="12" Opacity="0.65" TextWrapping="Wrap"/>
              </StackPanel>

              <Grid ColumnDefinitions="*,*">
                <StackPanel Grid.Column="0" Spacing="6" Margin="0,0,10,0">
                  <TextBlock Text="缓存上限" FontSize="12" Opacity="0.75"/>
                  <TextBox x:Name="CacheSizeBox" PlaceholderText="例如 8G"/>
                  <TextBlock x:Name="CacheSizeHint" Text="" FontSize="12" Opacity="0.65"/>
                </StackPanel>
                <StackPanel Grid.Column="1" Spacing="6">
                  <TextBlock Text="缓存块大小" FontSize="12" Opacity="0.75"/>
                  <ComboBox x:Name="BlockSizeBox" HorizontalAlignment="Stretch">
                    <ComboBoxItem Content="4 MiB"/>
                    <ComboBoxItem Content="8 MiB"/>
                    <ComboBoxItem Content="16 MiB（推荐）"/>
                    <ComboBoxItem Content="32 MiB"/>
                    <ComboBoxItem Content="64 MiB"/>
                  </ComboBox>
                  <TextBlock Text="块越大吞吐越高，但首块延迟也越大。" FontSize="12" Opacity="0.65" TextWrapping="Wrap"/>
                </StackPanel>
              </Grid>

              <StackPanel Spacing="4">
                <TextBlock x:Name="ReadAheadLabel" Text="顺序预取块数" FontSize="12" Opacity="0.75"/>
                <Slider x:Name="ReadAheadSlider" Minimum="0" Maximum="8" StepFrequency="1" Value="2"/>
                <TextBlock Text="检测到连续顺序读（视频播放）时提前往后拉多少块。" FontSize="12" Opacity="0.65" TextWrapping="Wrap"/>
              </StackPanel>
            </StackPanel>
          </Border>

          <Border Background="{ThemeResource CardBackgroundFillColorDefaultBrush}"
                  BorderBrush="{ThemeResource CardStrokeColorDefaultBrush}"
                  BorderThickness="1" CornerRadius="8" Padding="18">
            <StackPanel Spacing="14">
              <TextBlock Text="连播预取" FontSize="16" FontWeight="SemiBold"/>
              <ToggleSwitch x:Name="NextEpisodeBox" Header="自动预取下一集" OnContent="开" OffContent="关"/>
              <StackPanel Spacing="4">
                <TextBlock x:Name="ThresholdLabel" Text="触发进度" FontSize="12" Opacity="0.75"/>
                <Slider x:Name="ThresholdSlider" Minimum="10" Maximum="90" StepFrequency="5" Value="45"/>
                <TextBlock Text="当前视频播到这个进度时，后台开始整份拉取同目录下的下一集。" FontSize="12" Opacity="0.65" TextWrapping="Wrap"/>
              </StackPanel>
              <StackPanel Spacing="6">
                <TextBlock Text="预取文件大小上限" FontSize="12" Opacity="0.75"/>
                <TextBox x:Name="PrefetchMaxBox" PlaceholderText="例如 4G"/>
                <TextBlock Text="超过这个大小的文件不整份预取，避免原盘被拉进缓存。" FontSize="12" Opacity="0.65" TextWrapping="Wrap"/>
              </StackPanel>
            </StackPanel>
          </Border>

          <Border Background="{ThemeResource CardBackgroundFillColorDefaultBrush}"
                  BorderBrush="{ThemeResource CardStrokeColorDefaultBrush}"
                  BorderThickness="1" CornerRadius="8" Padding="18">
            <StackPanel Spacing="14">
              <TextBlock Text="传输限制" FontSize="16" FontWeight="SemiBold"/>
              <Grid ColumnDefinitions="*,*,*">
                <StackPanel Grid.Column="0" Spacing="6" Margin="0,0,10,0">
                  <TextBlock Text="下载限速（KB/s）" FontSize="12" Opacity="0.75"/>
                  <TextBox x:Name="DownLimitBox" PlaceholderText="0 = 不限速"/>
                </StackPanel>
                <StackPanel Grid.Column="1" Spacing="6" Margin="0,0,10,0">
                  <TextBlock Text="上传限速（KB/s）" FontSize="12" Opacity="0.75"/>
                  <TextBox x:Name="UpLimitBox" PlaceholderText="0 = 不限速"/>
                </StackPanel>
                <StackPanel Grid.Column="2" Spacing="6">
                  <TextBlock x:Name="ConcurrencyLabel" Text="最大并发" FontSize="12" Opacity="0.75"/>
                  <Slider x:Name="ConcurrencySlider" Minimum="1" Maximum="16" StepFrequency="1" Value="6"/>
                </StackPanel>
              </Grid>
              <TextBlock Text="并发过高可能触发远端或 CDN 的风控（表现为 403）。遇到卡顿时先把并发降到 2–4。" FontSize="12" Opacity="0.65" TextWrapping="Wrap"/>
              <ToggleSwitch x:Name="RiskGuardBox" Header="风控保护（撞到 403/429/5xx 时全局冷却，播放优先）" OnContent="开" OffContent="关"/>
              <Grid ColumnDefinitions="240,*">
                <StackPanel Grid.Column="0" Spacing="6" Margin="0,0,10,0">
                  <TextBlock x:Name="PrefetchConcurrencyLabel" Text="后台预取并发：1" FontSize="12" Opacity="0.75"/>
                  <Slider x:Name="PrefetchConcurrencySlider" Minimum="1" Maximum="4" StepFrequency="1" Value="1"/>
                </StackPanel>
                <StackPanel Grid.Column="1" Spacing="6">
                  <TextBlock Text="请求最小间隔（毫秒，0=不限）" FontSize="12" Opacity="0.75"/>
                  <TextBox x:Name="MinRequestGapBox" PlaceholderText="0"/>
                </StackPanel>
              </Grid>
              <TextBlock Text="风控保护开启后：任何请求撞到 403/429/5xx 都会让所有请求一起冷却（1s→2s→…→30s），冷却期间后台预取完全让路，正在播放的读优先。预取并发建议保持 1。" FontSize="12" Opacity="0.65" TextWrapping="Wrap"/>
            </StackPanel>
          </Border>

          <Border Background="{ThemeResource CardBackgroundFillColorDefaultBrush}"
                  BorderBrush="{ThemeResource CardStrokeColorDefaultBrush}"
                  BorderThickness="1" CornerRadius="8" Padding="18">
            <StackPanel Spacing="12">
              <TextBlock Text="写缓存" FontSize="16" FontWeight="SemiBold"/>
              <ToggleSwitch x:Name="WriteCacheBox" Header="启用写缓存" OnContent="开" OffContent="关"/>
              <TextBlock Text="开启后写入先落本地暂存、后台异步上传；关闭则每次写入都同步上传（更安全但更慢）。" FontSize="12" Opacity="0.65" TextWrapping="Wrap"/>
            </StackPanel>
          </Border>

          <StackPanel Orientation="Horizontal" Spacing="10">
            <Button x:Name="CacheSaveButton" Content="保存配置" Style="{ThemeResource AccentButtonStyle}"/>
            <Button x:Name="CacheResetButton" Content="恢复默认值"/>
          </StackPanel>
          <TextBlock Text="缓存与传输设置在重新挂载后生效。" FontSize="12" Opacity="0.65"/>

        </StackPanel>
      </ScrollViewer>

      <!-- ============ 页面 3：运行状态 ============ -->
      <Grid x:Name="PageStatus" Visibility="Collapsed" Margin="24,16,24,16" RowDefinitions="Auto,Auto,*">
        <StackPanel Grid.Row="0" Spacing="4" Margin="0,0,0,12">
          <TextBlock Text="运行状态" FontSize="18" FontWeight="SemiBold"/>
          <TextBlock x:Name="StatusDriverText" Text="" FontSize="12" Opacity="0.7" TextWrapping="Wrap"/>
        </StackPanel>

        <Border Grid.Row="1" x:Name="StatusEmpty"
                Background="{ThemeResource CardBackgroundFillColorDefaultBrush}"
                BorderBrush="{ThemeResource CardStrokeColorDefaultBrush}"
                BorderThickness="1" CornerRadius="8" Padding="18" Margin="0,0,0,12">
          <TextBlock Text="当前没有挂载任何盘符。到「挂载点」页面挂载后，这里会显示实时统计。" TextWrapping="Wrap" Opacity="0.8"/>
        </Border>

        <ScrollViewer Grid.Row="2" VerticalScrollBarVisibility="Auto" HorizontalScrollBarVisibility="Disabled">
          <StackPanel x:Name="StatusList" Spacing="12"/>
        </ScrollViewer>
      </Grid>

      <!-- ============ 页面 4：日志 ============ -->
      <Grid x:Name="PageLogs" Visibility="Collapsed" Margin="24,16,24,16" RowDefinitions="Auto,Auto,*">
        <StackPanel Grid.Row="0" Spacing="4" Margin="0,0,0,12">
          <TextBlock Text="日志" FontSize="18" FontWeight="SemiBold"/>
          <TextBlock x:Name="LogPathText" Text="" FontSize="12" Opacity="0.7" TextWrapping="Wrap"/>
        </StackPanel>

        <StackPanel Grid.Row="1" Orientation="Horizontal" Spacing="10" Margin="0,0,0,12">
          <ComboBox x:Name="LogLevelBox" MinWidth="120">
            <ComboBoxItem Content="全部"/>
            <ComboBoxItem Content="错误"/>
            <ComboBoxItem Content="警告"/>
            <ComboBoxItem Content="信息"/>
            <ComboBoxItem Content="调试"/>
          </ComboBox>
          <ToggleSwitch x:Name="LogAutoBox" Header="" IsOn="True" OnContent="自动刷新" OffContent="手动刷新"/>
          <Button x:Name="LogRefreshButton" Content="刷新"/>
          <Button x:Name="LogExportButton" Content="导出到文件"/>
          <Button x:Name="LogClearButton" Content="清空"/>
        </StackPanel>

        <TextBox Grid.Row="2" x:Name="LogBox" IsReadOnly="True" AcceptsReturn="True"
                 TextWrapping="NoWrap" FontFamily="Consolas" FontSize="12"
                 VerticalAlignment="Stretch" HorizontalAlignment="Stretch"
                 ScrollViewer.HorizontalScrollBarVisibility="Auto"
                 ScrollViewer.VerticalScrollBarVisibility="Auto"/>
      </Grid>

      <!-- ============ 页面 5：设置 ============ -->
      <ScrollViewer x:Name="PageSettings" Visibility="Collapsed" Margin="24,16,24,16"
                    VerticalScrollBarVisibility="Auto" HorizontalScrollBarVisibility="Disabled">
        <StackPanel Spacing="16" MaxWidth="760" HorizontalAlignment="Left">

          <InfoBar x:Name="SettingsMsgBar" IsOpen="False" Severity="Informational" IsClosable="True"/>

          <Border Background="{ThemeResource CardBackgroundFillColorDefaultBrush}"
                  BorderBrush="{ThemeResource CardStrokeColorDefaultBrush}"
                  BorderThickness="1" CornerRadius="8" Padding="18">
            <StackPanel Spacing="14">
              <TextBlock Text="启动与托盘" FontSize="16" FontWeight="SemiBold"/>
              <ToggleSwitch x:Name="AutoStartBox" Header="开机自动启动" OnContent="开" OffContent="关"/>
              <ToggleSwitch x:Name="StartMinBox" Header="启动时最小化到托盘" OnContent="开" OffContent="关"/>
              <ToggleSwitch x:Name="CloseTrayBox" Header="点击关闭按钮时收进托盘" OnContent="开" OffContent="关"/>
              <TextBlock x:Name="AutoStartHint" Text="" FontSize="12" Opacity="0.7" TextWrapping="Wrap"/>
            </StackPanel>
          </Border>

          <Border Background="{ThemeResource CardBackgroundFillColorDefaultBrush}"
                  BorderBrush="{ThemeResource CardStrokeColorDefaultBrush}"
                  BorderThickness="1" CornerRadius="8" Padding="18">
            <StackPanel Spacing="14">
              <TextBlock Text="点播列表跟随" FontSize="16" FontWeight="SemiBold"/>
              <ToggleSwitch x:Name="PlaylistFollowBox" Header="按点播软件的播放列表预取下一集" OnContent="开" OffContent="关"/>
              <ToggleSwitch x:Name="PlaylistAutoDiscoverBox" Header="自动识别点播软件进程与端口" OnContent="开" OffContent="关"/>
              <TextBlock Text="关闭「自动识别」后本程序不会枚举进程、不会试探端口，只按下面手填的地址读取；再关掉最上面的开关则完全不联动，只做正常挂载。" FontSize="12" Opacity="0.65" TextWrapping="Wrap"/>
              <Grid ColumnDefinitions="240,*">
                <StackPanel Grid.Column="0" Spacing="6" Margin="0,0,10,0">
                  <TextBlock Text="点播状态接口地址" FontSize="12" Opacity="0.75"/>
                  <TextBox x:Name="PlaylistUrlBox" PlaceholderText="http://127.0.0.1:8080/api/state"/>
                </StackPanel>
                <StackPanel Grid.Column="1" Spacing="6">
                  <TextBlock Text="轮询间隔（秒）" FontSize="12" Opacity="0.75"/>
                  <TextBox x:Name="PlaylistPollBox" PlaceholderText="5"/>
                </StackPanel>
              </Grid>
              <StackPanel Spacing="6">
                <TextBlock Text="自定义进程名（逗号分隔，留空则只用内置匹配）" FontSize="12" Opacity="0.75"/>
                <TextBox x:Name="PlaylistNamesBox" PlaceholderText="斗鱼点播影院, DouyuVod"/>
              </StackPanel>
              <StackPanel Spacing="6">
                <TextBlock Text="自定义软件路径（可执行文件或安装目录，留空则不按路径匹配）" FontSize="12" Opacity="0.75"/>
                <TextBox x:Name="PlaylistPathBox" PlaceholderText="C:\Program Files\MyVod"/>
              </StackPanel>
              <StackPanel Orientation="Horizontal" Spacing="10">
                <Button x:Name="PlaylistDetectButton" Content="立即探测"/>
                <TextBlock x:Name="PlaylistDetectText" Text="" FontSize="12" Opacity="0.8" VerticalAlignment="Center" TextWrapping="Wrap"/>
              </StackPanel>
              <StackPanel Spacing="6">
                <TextBlock x:Name="PlaylistAheadLabel" Text="提前预取 2 集" FontSize="12" Opacity="0.75"/>
                <Slider x:Name="PlaylistAheadSlider" Minimum="1" Maximum="10" StepFrequency="1" Value="2"/>
              </StackPanel>
              <TextBlock Text="开启后会读取点播软件的「当前播放 / 队列 / 片库」状态，把接下来要播的视频提前整份拉进缓存。队列里的点播优先，其次按片库轮播顺序；暂停恢复时优先预取续播点。开关立即生效，不需要重启。" FontSize="12" Opacity="0.65" TextWrapping="Wrap"/>
            </StackPanel>
          </Border>

          <Border Background="{ThemeResource CardBackgroundFillColorDefaultBrush}"
                  BorderBrush="{ThemeResource CardStrokeColorDefaultBrush}"
                  BorderThickness="1" CornerRadius="8" Padding="18">
            <StackPanel Spacing="14">
              <TextBlock Text="日志" FontSize="16" FontWeight="SemiBold"/>
              <Grid ColumnDefinitions="240,*">
                <StackPanel Grid.Column="0" Spacing="6" Margin="0,0,10,0">
                  <TextBlock Text="记录级别" FontSize="12" Opacity="0.75"/>
                  <ComboBox x:Name="LogLevelSettingBox" HorizontalAlignment="Stretch">
                    <ComboBoxItem Content="error"/>
                    <ComboBoxItem Content="warn"/>
                    <ComboBoxItem Content="info"/>
                    <ComboBoxItem Content="debug"/>
                    <ComboBoxItem Content="trace"/>
                  </ComboBox>
                </StackPanel>
                <StackPanel Grid.Column="1" Spacing="6">
                  <TextBlock Text="日志文件保留天数" FontSize="12" Opacity="0.75"/>
                  <TextBox x:Name="LogKeepBox" PlaceholderText="7"/>
                </StackPanel>
              </Grid>
              <TextBlock Text="级别修改在重启程序后生效；「日志」页面显示的环形缓冲不受影响。" FontSize="12" Opacity="0.65" TextWrapping="Wrap"/>
            </StackPanel>
          </Border>

          <Border Background="{ThemeResource CardBackgroundFillColorDefaultBrush}"
                  BorderBrush="{ThemeResource CardStrokeColorDefaultBrush}"
                  BorderThickness="1" CornerRadius="8" Padding="18">
            <StackPanel Spacing="12">
              <TextBlock Text="WinFsp 驱动" FontSize="16" FontWeight="SemiBold"/>
              <TextBlock x:Name="DriverText" Text="" TextWrapping="Wrap" FontSize="13"/>
              <StackPanel Orientation="Horizontal" Spacing="10">
                <Button x:Name="DriverOpenButton" Content="打开下载页"/>
                <Button x:Name="DriverRecheckButton" Content="重新检测"/>
              </StackPanel>
              <TextBlock Text="本程序复用系统里已安装的 WinFsp，不会自行安装驱动，也不会改动已有挂载（例如 RaiDrive）。" FontSize="12" Opacity="0.65" TextWrapping="Wrap"/>
            </StackPanel>
          </Border>

          <Border Background="{ThemeResource CardBackgroundFillColorDefaultBrush}"
                  BorderBrush="{ThemeResource CardStrokeColorDefaultBrush}"
                  BorderThickness="1" CornerRadius="8" Padding="18">
            <StackPanel Spacing="12">
              <TextBlock Text="配置备份" FontSize="16" FontWeight="SemiBold"/>
              <StackPanel Orientation="Horizontal" Spacing="10">
                <Button x:Name="ConfigExportButton" Content="导出配置…"/>
                <Button x:Name="ConfigImportButton" Content="导入配置…"/>
              </StackPanel>
              <TextBlock x:Name="ConfigIoText" Text="" FontSize="12" Opacity="0.8" TextWrapping="Wrap" IsTextSelectionEnabled="True"/>
              <TextBlock Text="导出的是当前配置（含挂载点、缓存参数、点播联动）。密码用 Windows DPAPI 加密保存，只有导出时的那台机器、那个账户能解开——换机器导入后需要重新输入密码。导入会整体覆盖当前配置，覆盖前自动备份一份。" FontSize="12" Opacity="0.65" TextWrapping="Wrap"/>
            </StackPanel>
          </Border>

          <Border Background="{ThemeResource CardBackgroundFillColorDefaultBrush}"
                  BorderBrush="{ThemeResource CardStrokeColorDefaultBrush}"
                  BorderThickness="1" CornerRadius="8" Padding="18">
            <StackPanel Spacing="10">
              <TextBlock Text="路径" FontSize="16" FontWeight="SemiBold"/>
              <TextBlock x:Name="PathsText" Text="" FontSize="12" Opacity="0.8" TextWrapping="Wrap" IsTextSelectionEnabled="True"/>
              <TextBlock x:Name="PortableText" Text="" FontSize="12" Opacity="0.8" TextWrapping="Wrap"/>
            </StackPanel>
          </Border>

          <Border Background="{ThemeResource CardBackgroundFillColorDefaultBrush}"
                  BorderBrush="{ThemeResource CardStrokeColorDefaultBrush}"
                  BorderThickness="1" CornerRadius="8" Padding="18">
            <StackPanel Spacing="10">
              <TextBlock Text="关于" FontSize="16" FontWeight="SemiBold"/>
              <TextBlock x:Name="AboutText" Text="" FontSize="12" Opacity="0.8" TextWrapping="Wrap"/>
            </StackPanel>
          </Border>

        </StackPanel>
      </ScrollViewer>

    </Grid>
  </NavigationView>

  <!-- ================= 状态栏 ================= -->
  <Border Grid.Row="2" Padding="18,8"
          BorderThickness="0,1,0,0"
          BorderBrush="{ThemeResource DividerStrokeColorDefaultBrush}">
    <Grid ColumnDefinitions="*,Auto">
      <TextBlock x:Name="StatusText" Grid.Column="0" FontSize="12" Opacity="0.8"
                 VerticalAlignment="Center" TextTrimming="CharacterEllipsis"/>
      <TextBlock x:Name="StatusRight" Grid.Column="1" FontSize="12" Opacity="0.65"
                 VerticalAlignment="Center" Margin="16,0,0,0"/>
    </Grid>
  </Border>

</Grid>
"##;

/// 状态页里每张挂载卡片的 XAML 模板（运行时用 `XamlReader::Load` 实例化）。
///
/// 卡片里的数字由 Rust 侧按 `x:Name` 填，所以每张卡片都要有独立 namescope——
/// 这也是为什么不能用一个模板 + 数据绑定：`XamlReader` 每次 `Load`
/// 都会新建一个 namescope，正好满足「多张卡片互不干扰」。
pub const STATUS_CARD: &str = r##"
<Border xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
        xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
        Background="{ThemeResource CardBackgroundFillColorDefaultBrush}"
        BorderBrush="{ThemeResource CardStrokeColorDefaultBrush}"
        BorderThickness="1" CornerRadius="8" Padding="18">
  <StackPanel Spacing="12">
    <Grid ColumnDefinitions="*,Auto">
      <StackPanel Grid.Column="0" Spacing="2">
        <TextBlock x:Name="CardTitle" FontSize="16" FontWeight="SemiBold"/>
        <TextBlock x:Name="CardSub" FontSize="12" Opacity="0.7" TextTrimming="CharacterEllipsis"/>
      </StackPanel>
      <StackPanel Grid.Column="1" Orientation="Horizontal" Spacing="8" VerticalAlignment="Center">
        <Button x:Name="CardOpenButton" Content="打开"/>
        <Button x:Name="CardClearButton" Content="清缓存"/>
        <Button x:Name="CardUnmountButton" Content="卸载"/>
      </StackPanel>
    </Grid>

    <ProgressBar x:Name="CardCacheBar" Minimum="0" Maximum="100" Height="6"/>

    <Grid ColumnDefinitions="*,*,*,*">
      <StackPanel Grid.Column="0" Spacing="2">
        <TextBlock Text="缓存占用" FontSize="11" Opacity="0.65"/>
        <TextBlock x:Name="CardCache" FontSize="14"/>
      </StackPanel>
      <StackPanel Grid.Column="1" Spacing="2">
        <TextBlock Text="缓存命中率" FontSize="11" Opacity="0.65"/>
        <TextBlock x:Name="CardHit" FontSize="14"/>
      </StackPanel>
      <StackPanel Grid.Column="2" Spacing="2">
        <TextBlock Text="已运行" FontSize="11" Opacity="0.65"/>
        <TextBlock x:Name="CardUptime" FontSize="14"/>
      </StackPanel>
      <StackPanel Grid.Column="3" Spacing="2">
        <TextBlock Text="待处理预取" FontSize="11" Opacity="0.65"/>
        <TextBlock x:Name="CardPending" FontSize="14"/>
      </StackPanel>
    </Grid>

    <Grid ColumnDefinitions="*,*,*,*">
      <StackPanel Grid.Column="0" Spacing="2">
        <TextBlock Text="网络读取" FontSize="11" Opacity="0.65"/>
        <TextBlock x:Name="CardNet" FontSize="14"/>
      </StackPanel>
      <StackPanel Grid.Column="1" Spacing="2">
        <TextBlock Text="缓存读取" FontSize="11" Opacity="0.65"/>
        <TextBlock x:Name="CardLocal" FontSize="14"/>
      </StackPanel>
      <StackPanel Grid.Column="2" Spacing="2">
        <TextBlock Text="预取块 / 集" FontSize="11" Opacity="0.65"/>
        <TextBlock x:Name="CardPrefetch" FontSize="14"/>
      </StackPanel>
      <StackPanel Grid.Column="3" Spacing="2">
        <TextBlock Text="限流 / 错误" FontSize="11" Opacity="0.65"/>
        <TextBlock x:Name="CardErrors" FontSize="14"/>
      </StackPanel>
    </Grid>
  </StackPanel>
</Border>
"##;

/// 挂载点列表里每一项的 XAML。
pub const PROFILE_ITEM: &str = r##"
<Button xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
        xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
        HorizontalAlignment="Stretch" HorizontalContentAlignment="Left"
        Padding="12,10" Margin="0">
  <Grid ColumnDefinitions="*,Auto">
    <StackPanel Grid.Column="0" Spacing="2">
      <TextBlock x:Name="ItemName" FontSize="14" TextTrimming="CharacterEllipsis"/>
      <TextBlock x:Name="ItemSub" FontSize="11" Opacity="0.65" TextTrimming="CharacterEllipsis"/>
    </StackPanel>
    <TextBlock x:Name="ItemBadge" Grid.Column="1" FontSize="11" VerticalAlignment="Center" Margin="8,0,0,0"/>
  </Grid>
</Button>
"##;
