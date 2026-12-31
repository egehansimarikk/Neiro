; Neiro - Windows Installer Script (Inno Setup 6+)
#ifndef MyAppVersion
  #define MyAppVersion "0.1.9"
#endif

#define MyAppName "Neiro"
#define MyAppPublisher "egehansimarikk"
#define MyAppURL "https://github.com/egehansimarikk/Neiro"
#define MyAppExeName "neiro.exe"
#define MyAppId "{{9B4E2A7C-6D1F-4C8B-9E3A-7F12D5C8A019}"

[Setup]
AppId={#MyAppId}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL={#MyAppURL}/issues
AppUpdatesURL={#MyAppURL}/releases

; Varsayilan: UAC gerektirmeyen kullanici kurulumu (isteyen Admin secip Program Files'a kurabilir)
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
AllowNoIcons=yes

; Mimari ve Windows surum destegi (64-bit Windows 10+)
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0

; Gorsel & Modern Wizard
WizardStyle=modern
DisableProgramGroupPage=auto
ShowLanguageDialog=auto
SetupIconFile=..\..\assets\neiro.ico
; Banner gorsellerin hazir olunca asagidaki 2 satiri ac:
; WizardImageFile=wizard-sidebar.bmp
; WizardSmallImageFile=wizard-small.bmp
UninstallDisplayIcon={app}\{#MyAppExeName}
UninstallDisplayName={#MyAppName}

; Guncelleme sirasinda acik uygulamayi yonet
CloseApplications=yes
CloseApplicationsFilter={#MyAppExeName}
RestartApplications=no
; Self-updates relaunch explicitly in [Run] after Neiro has exited.

; Cikti ve sikistirma
OutputDir=..\..\dist
OutputBaseFilename=Neiro-Setup-{#MyAppVersion}-x64
Compression=lzma2/ultra64
SolidCompression=yes
LZMAUseSeparateProcess=yes

; Lisans dosyasi (repoda varsa otomatik gosterir)
LicenseFile=..\..\LICENSE

; Surum bilgisi (Windows dosya ozellikleri)
VersionInfoVersion={#MyAppVersion}.0
VersionInfoCompany={#MyAppPublisher}
VersionInfoDescription={#MyAppName} Desktop Installer
VersionInfoProductName={#MyAppName}
VersionInfoProductVersion={#MyAppVersion}

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "turkish"; MessagesFile: "compiler:Languages\Turkish.isl"
Name: "german"; MessagesFile: "compiler:Languages\German.isl"

[CustomMessages]
english.CreateDesktopIcon=Create a &desktop shortcut
turkish.CreateDesktopIcon=&Masaüstü kısayolu oluştur
german.CreateDesktopIcon=&Desktopverknüpfung erstellen

english.LaunchProgram=Launch {#MyAppName}
turkish.LaunchProgram={#MyAppName}'yu başlat
german.LaunchProgram={#MyAppName} starten

english.RemoveUserData=Do you also want to remove your Neiro settings, sessions, and offline audio cache?
turkish.RemoveUserData=Neiro ayarlarınızı, oturumlarınızı ve çevrimdışı ses önbelleğinizi de silmek istiyor musunuz?
german.RemoveUserData=Möchten Sie auch Ihre Neiro-Einstellungen, Sitzungen und den Offline-Audio-Cache entfernen?

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "..\..\target\release\{#MyAppExeName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
; Eger build ciktisinda ekstra .dll varsa buraya ekleyebilirsin:
; Source: "..\..\target\release\*.dll"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist

[Icons]
; AppUserModelID: src/platform.rs icindeki APP_ID ile ayni olmali (medya denetimlerindeki ad ve ikon)
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; AppUserModelID: "io.github.egehansimarikk.Neiro"
Name: "{group}\{cm:UninstallProgram,{#MyAppName}}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram}"; Flags: nowait postinstall skipifsilent

Filename: "{app}\{#MyAppExeName}"; Flags: nowait runasoriginaluser; Check: IsSelfUpdate

[Code]
function IsSelfUpdate: Boolean;
begin
  Result := WizardSilent and (ExpandConstant('{param:NEIROUPDATE|0}') = '1');
end;

// Kaldirma (uninstall) sirasinda kullanici verilerini ve offline cache'i istege bagli temizle
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  RoamingDir, LocalDir: String;
begin
  if (CurUninstallStep = usPostUninstall) and (not UninstallSilent) then
  begin
    RoamingDir := ExpandConstant('{userappdata}\neiro');
    LocalDir := ExpandConstant('{localappdata}\neiro');
    if DirExists(RoamingDir) or DirExists(LocalDir) then
    begin
      if MsgBox(CustomMessage('RemoveUserData'), mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES then
      begin
        if DirExists(RoamingDir) then
          DelTree(RoamingDir, True, True, True);
        if DirExists(LocalDir) then
          DelTree(LocalDir, True, True, True);
      end;
    end;
  end;
end;
